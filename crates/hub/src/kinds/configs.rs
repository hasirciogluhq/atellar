use atellar_api::v1;
use connectrpc::ConnectError;

use crate::Hub;
use crate::api::{Api, api};

/// Implements the versions of the data of a Config or Secret.
macro_rules! versions {
    ($kind:ident, $revision:ident) => {
        const MAX_VERSIONS: usize = 10;

        /// Takes over the versions of `old` and adds the data as the newest
        /// one if it changed.
        fn record(object: &mut v1::$kind, old: Option<&v1::$kind>) {
            let revision = |version, object: &v1::$kind, time| v1::$revision {
                version,
                data: object.data.clone(),
                create_time: time,
                ..Default::default()
            };
            let mut history = old.map(|old| old.history.clone()).unwrap_or_default();
            // Stored before there were versions, or by the Hub itself.
            if let Some(old) = old.filter(|old| old.history.is_empty()) {
                history.push(revision(1, old, old.meta.update_time.clone()));
            }
            if history.last().is_none_or(|last| last.data != object.data) {
                let version = history.last().map_or(0, |last| last.version) + 1;
                history.push(revision(version, object, atellar_api::timestamp(std::time::SystemTime::now()).into()));
            }
            history.drain(..history.len().saturating_sub(MAX_VERSIONS));
            object.history = history;
        }

        /// The data of the chosen version becomes the newest version.
        async fn rollback(
            hub: &Hub,
            ctx: &connectrpc::RequestContext,
            (namespace, name, version): (String, String, i64),
        ) -> connectrpc::ServiceResult<v1::$kind> {
            hub.write(ctx, (namespace.clone(), name.clone()), move |hub, caller| async move {
                let table = <v1::$kind as atellar_store::Object>::KIND.table();
                hub.access(&caller).await?.check(table, atellar_auth::Verb::Write, &namespace)?;
                let mut found = false;
                let objects = hub.table();
                let rolled_back = objects.mutate(&namespace, &name, |object: &mut v1::$kind| {
                    let target = match (version, object.history.as_slice()) {
                        (0, [.., previous, _]) => previous.version,
                        (version, _) => version,
                    };
                    let data = object.history.iter().find(|r| r.version == target).map(|r| r.data.clone());
                    found = data.is_some();
                    if let Some(data) = data {
                        let old = object.clone();
                        object.data = data;
                        record(object, Some(&old));
                    }
                    found
                });
                let rolled_back = rolled_back.await?;
                if !found {
                    return Err(ConnectError::not_found("no such version"));
                }
                rolled_back.written(&hub).await;
                Ok(hub.shown(rolled_back))
            })
            .await
        }
    };
}
pub(super) use versions;

versions!(Config, ConfigRevision);

impl Api for v1::Config {
    async fn prepare(&mut self, _: &Hub) -> Result<(), ConnectError> {
        record(self, None);
        Ok(())
    }

    async fn update(&mut self, old: &Self, _: &Hub) -> Result<(), ConnectError> {
        record(self, Some(old));
        Ok(())
    }
}

api! { ConfigService for Config {
    list: list_configs -> ListConfigsResponse,
    get: get_config,
    watch: watch_configs -> ConfigEvent,
    create: create_config(CreateConfigRequest.config),
    update: update_config,
    delete: delete_config,
    other: {
        async fn rollback_config(
            &self,
            ctx: connectrpc::RequestContext,
            request: connectrpc::ServiceRequest<'_, v1::RollbackConfigRequest>,
        ) -> connectrpc::ServiceResult<v1::Config> {
            let req = request.to_owned_message();
            rollback(self, &ctx, (req.namespace, req.name, req.version)).await
        }
    }
} }
