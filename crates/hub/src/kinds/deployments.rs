use std::time::SystemTime;

use atellar_api::{Message, timestamp, v1};
use atellar_auth::Verb;
use connectrpc::{ConnectError, RequestContext, ServiceRequest, ServiceResult};
use sha2::{Digest, Sha256};

use super::containers::{validate_count, validate_template};
use crate::Hub;
use crate::api::{Api, api};

const MAX_REVISIONS: usize = 10;

impl Api for v1::Deployment {
    async fn prepare(&mut self, hub: &Hub) -> Result<(), ConnectError> {
        validate(self)?;
        self.history.clear();
        let cluster = hub.place(&self.placement, &self.template.spec).await?;
        self.status = v1::DeploymentStatus { cluster, ..Default::default() }.into();
        record(self);
        Ok(())
    }

    async fn update(&mut self, old: &Self, _: &Hub) -> Result<(), ConnectError> {
        validate(self)?;
        self.placement.clone_from(&old.placement);
        self.history.clone_from(&old.history);
        self.status.clone_from(&old.status);
        record(self);
        Ok(())
    }

    fn spec(&self) -> Option<&v1::ContainerSpec> {
        Some(&self.template.spec)
    }
}

fn validate(d: &mut v1::Deployment) -> Result<(), ConnectError> {
    for (what, count) in [("replicas", d.replicas), ("maxSurge", d.max_surge), ("maxUnavailable", d.max_unavailable)] {
        validate_count(what, count)?;
    }
    if d.max_surge == 0 && d.max_unavailable == 0 {
        d.max_surge = 1;
    }
    validate_template(&d.meta.namespace, d.template.get_or_insert_default())
}

/// Identifies a template; containers carry it as their revision. It hashes the
/// protobuf encoding with the labels in order: a map encodes like its entries
/// one after the other.
fn template_hash(template: &v1::Template) -> String {
    let mut labels: Vec<_> = template.labels.iter().collect();
    labels.sort_unstable();
    let mut hash = Sha256::new();
    for (k, v) in labels {
        let label = [(k.clone(), v.clone())].into_iter().collect();
        hash.update(v1::Template { labels: label, ..Default::default() }.encode_to_vec());
    }
    hash.update(v1::Template { spec: template.spec.clone(), ..Default::default() }.encode_to_vec());
    hex::encode(&hash.finalize()[..5])
}

/// Appends the current template to the history when it changed.
fn record(d: &mut v1::Deployment) {
    let last = d.history.last();
    if last.is_some_and(|last| last.template == d.template) {
        return;
    }
    let revision = last.map_or(0, |last| last.revision) + 1;
    d.history.push(v1::DeploymentRevision {
        revision,
        hash: template_hash(&d.template),
        template: d.template.clone(),
        create_time: timestamp(SystemTime::now()).into(),
        ..Default::default()
    });
    let excess = d.history.len().saturating_sub(MAX_REVISIONS);
    d.history.drain(..excess);
    d.status.get_or_insert_default().revision = revision;
}

api! { DeploymentService for Deployment {
    list: list_deployments -> ListDeploymentsResponse,
    get: get_deployment,
    watch: watch_deployments -> DeploymentEvent,
    create: create_deployment(CreateDeploymentRequest.deployment),
    update: update_deployment,
    delete: delete_deployment,
    other: {
        /// The template of the chosen revision becomes the newest revision.
        async fn rollback_deployment(
            &self,
            ctx: RequestContext,
            request: ServiceRequest<'_, v1::RollbackDeploymentRequest>,
        ) -> ServiceResult<v1::Deployment> {
            let req = request.to_owned_message();
            self.write(&ctx, (req.namespace.clone(), req.name.clone()), |hub, caller| async move {
                let access = hub.access(&caller).await?;
                access.check("deployments", Verb::Write, &req.namespace)?;
                let deployments = hub.table::<v1::Deployment>();
                let old = deployments.get(&req.namespace, &req.name).await?;
                let target = match (req.revision, old.history.as_slice()) {
                    (0, [.., previous, _]) => previous.revision,
                    (revision, _) => revision,
                };
                let Some(revision) = old.history.iter().find(|r| r.revision == target) else {
                    return Err(ConnectError::not_found("no such revision"));
                };
                let template = revision.template.clone();
                hub.check_spec(&access, &req.namespace, &template.spec).await?;
                let rolled_back = deployments.mutate(&req.namespace, &req.name, |d| {
                    d.template.clone_from(&template);
                    record(d);
                    true
                });
                Ok(std::sync::Arc::unwrap_or_clone(rolled_back.await?))
            })
            .await
        }
    }
} }

#[cfg(test)]
mod tests {
    use v1::__buffa::oneof::mount;

    use super::*;

    /// Version 1 hashed the fields in another order (oneofs last). An upgrade
    /// must not roll out every Deployment again because of that.
    #[test]
    fn the_same_template_is_no_new_revision() {
        let mount = v1::Mount {
            path: "/d".into(),
            source: Some(mount::Source::HostPath("/h".into())),
            read_only: true,
            ..Default::default()
        };
        let spec = v1::ContainerSpec { mounts: vec![mount], ..Default::default() };
        let mut d = v1::Deployment {
            template: v1::Template { spec: spec.into(), ..Default::default() }.into(),
            ..Default::default()
        };
        record(&mut d);
        d.history[0].hash = "2f156ba374".into();
        record(&mut d);
        assert_eq!((d.history.len(), d.history[0].hash.as_str()), (1, "2f156ba374"));
    }

    #[test]
    fn history_keeps_the_last_templates() {
        let mut d = v1::Deployment::default();
        for i in 1..=12 {
            d.template.get_or_insert_default().spec.get_or_insert_default().image = format!("nginx:{i}");
            record(&mut d);
            record(&mut d);
        }
        let revisions: Vec<i64> = d.history.iter().map(|r| r.revision).collect();
        assert_eq!(revisions, (3..=12).collect::<Vec<_>>());
        assert_eq!(d.status.revision, 12);
    }
}
