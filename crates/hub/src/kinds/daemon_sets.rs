use atellar_api::{Message, MessageField, v1};
use atellar_auth::SYSTEM_NAMESPACE;
use atellar_store::Result;
use connectrpc::ConnectError;

use super::containers::validate_template;
use super::system_object;
use crate::Hub;
use crate::api::{Api, api};

/// The statuses reported by each cluster are kept under
/// `dsstatus/<namespace>/<name>/<cluster>`.
const STATUS_PREFIX: &str = "dsstatus/";

/// DaemonSets have no single cluster: every Manager whose cluster matches the
/// placement gets them through its feed.
impl Api for v1::DaemonSet {
    async fn prepare(&mut self, _: &Hub) -> Result<(), ConnectError> {
        self.status = MessageField::none();
        validate_template(&self.meta.namespace, self.template.get_or_insert_default())
    }

    async fn update(&mut self, old: &Self, _: &Hub) -> Result<(), ConnectError> {
        changeable(old)?;
        self.status.clone_from(&old.status);
        validate_template(&self.meta.namespace, self.template.get_or_insert_default())
    }

    async fn remove(&self, hub: &Hub) -> Result<(), ConnectError> {
        changeable(self)?;
        let prefix = status_prefix(&self.meta);
        hub.forget_daemon_set_status(|key| key.starts_with(&prefix)).await?;
        Ok(())
    }

    fn spec(&self) -> Option<&v1::ContainerSpec> {
        Some(&self.template.spec)
    }
}

fn changeable(daemon_set: &v1::DaemonSet) -> Result<(), ConnectError> {
    if daemon_set.meta.namespace == SYSTEM_NAMESPACE { Err(system_object()) } else { Ok(()) }
}

fn status_prefix(meta: &v1::Meta) -> String {
    format!("{STATUS_PREFIX}{}/{}/", meta.namespace, meta.name)
}

impl Hub {
    /// Sums the status of a cluster and the last ones of the other clusters.
    pub(crate) async fn daemon_set_status(&self, cluster: &str, reported: &v1::DaemonSet) -> Result<()> {
        let prefix = status_prefix(&reported.meta);
        self.store.set_key(&format!("{prefix}{cluster}"), &reported.status.encode_to_vec(), None).await?;
        // Ordered by cluster.
        let statuses = self.store.list_keys(&prefix).await?;
        let mut sum = v1::DaemonSetStatus::default();
        for (key, status) in &statuses {
            let Ok(status) = v1::DaemonSetStatus::decode_from_slice(status) else { continue };
            sum.clusters.push(key[prefix.len()..].to_owned());
            sum.desired += status.desired;
            sum.ready += status.ready;
            sum.public_addresses.extend(status.public_addresses);
        }
        sum.public_addresses.sort_unstable();
        sum.public_addresses.dedup();
        self.change(&reported.meta, |stored: &mut v1::DaemonSet| {
            let status = sum.clone().into();
            let changed = stored.status != status;
            stored.status = status;
            changed
        })
        .await?;
        Ok(())
    }

    /// Drops the reported statuses whose key matches.
    pub(super) async fn forget_daemon_set_status(&self, matches: impl Fn(&str) -> bool) -> Result<()> {
        for key in self.store.list_keys(STATUS_PREFIX).await?.keys().filter(|key| matches(key)) {
            self.store.delete_key(key).await?;
        }
        Ok(())
    }
}

api! { DaemonSetService for DaemonSet {
    list: list_daemon_sets -> ListDaemonSetsResponse,
    get: get_daemon_set,
    watch: watch_daemon_sets -> DaemonSetEvent,
    create: create_daemon_set(CreateDaemonSetRequest.daemon_set),
    update: update_daemon_set,
    delete: delete_daemon_set,
} }
