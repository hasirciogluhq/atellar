use std::time::SystemTime;

use atellar_api::v1::RolloutState;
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
    if d.progress_deadline_seconds < 0 {
        return Err(ConnectError::invalid_argument("progressDeadlineSeconds must not be negative"));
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
    let status = d.status.get_or_insert_default();
    (status.revision, status.rolled_back_from) = (revision, 0);
    status.rollout = RolloutState::Progressing.into();
    status.message.clear();
}

/// The last revision that worked and has another template than the current one.
fn last_working(d: &v1::Deployment) -> Option<&v1::DeploymentRevision> {
    let current = d.history.last()?;
    d.history.iter().rev().find(|r| r.worked && r.template != current.template)
}

/// Takes the status its Manager reports. The first time a rollout of a template
/// fails, the last working one becomes the newest revision. Who sets a failed
/// template again wants it, and a rollback that fails does not lead further
/// back. Returns whether anything changed, and what to tell when it failed.
pub(crate) fn take_status(d: &mut v1::Deployment, reported: &v1::DeploymentStatus) -> (bool, Option<v1::Event>) {
    let old = v1::DeploymentStatus::clone(&d.status);
    let same_rollout = reported.revision == old.revision;
    let mut status = v1::DeploymentStatus {
        cluster: old.cluster.clone(),
        revision: old.revision,
        rolled_back_from: old.rolled_back_from,
        ..reported.clone()
    };
    if !same_rollout {
        (status.rollout, status.message) = (old.rollout, old.message.clone());
    }
    let rolled_back = old.rolled_back_from != 0;
    let mut changed = status != old;
    d.status = status.into();
    let Some(last) = d.history.last_mut().filter(|_| same_rollout) else { return (changed, None) };
    if reported.rollout == RolloutState::Complete && reported.ready_replicas > 0 && !last.worked {
        last.worked = true;
        changed = true;
    }
    if reported.rollout != RolloutState::Failed || !last.failure.is_empty() {
        return (changed, None);
    }
    last.failure.clone_from(&reported.message);
    let last = last.clone();
    let failed_before = d.history.iter().rev().skip(1).any(|r| r.template == last.template && !r.failure.is_empty());
    let may = !d.disable_auto_rollback && !last.worked && !rolled_back && !failed_before;
    let target = last_working(d).filter(|_| may).cloned();
    let (reason, then) = match target {
        Some(target) => {
            d.template = target.template;
            record(d);
            d.status.get_or_insert_default().rolled_back_from = last.revision;
            ("RolledBack", format!("; back to revision {}", target.revision))
        }
        None => ("RolloutFailed", String::new()),
    };
    let now = timestamp(SystemTime::now());
    let event = v1::Event {
        meta: v1::Meta {
            name: format!("{}-revision-{}-failed", d.meta.name, last.revision),
            namespace: d.meta.namespace.clone(),
            ..Default::default()
        }
        .into(),
        r#type: "Warning".into(),
        reason: reason.into(),
        object: format!("deployment/{}", d.meta.name),
        message: format!("revision {} failed: {}{then}", last.revision, last.failure),
        count: 1,
        first_time: now.clone().into(),
        last_time: now.into(),
        ..Default::default()
    };
    (true, Some(event))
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
                let target = match (req.revision, last_working(&old), old.history.as_slice()) {
                    (0, Some(working), _) => working.revision,
                    (0, None, [.., previous, _]) => previous.revision,
                    (revision, ..) => revision,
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
    fn a_failed_rollout_returns_once() {
        fn set(d: &mut v1::Deployment, image: &str) {
            d.template.get_or_insert_default().spec.get_or_insert_default().image = image.into();
            record(d);
        }
        fn report(d: &mut v1::Deployment, revision: i64, rollout: RolloutState) -> (bool, Option<v1::Event>) {
            let status = v1::DeploymentStatus {
                revision,
                rollout: rollout.into(),
                ready_replicas: 1,
                message: if rollout == RolloutState::Failed { "crashes".into() } else { String::new() },
                ..Default::default()
            };
            take_status(d, &status)
        }
        // The image, revision, revision that was left and state.
        let state = |d: &v1::Deployment| {
            let status = &d.status;
            (d.template.spec.image.clone(), status.revision, status.rolled_back_from, status.rollout.to_i32())
        };
        let (progressing, failed) = (RolloutState::Progressing as i32, RolloutState::Failed as i32);

        let mut d =
            v1::Deployment { meta: v1::Meta { name: "web".into(), ..Default::default() }.into(), ..Default::default() };
        set(&mut d, "never worked");
        assert_eq!(report(&mut d, 1, RolloutState::Failed).1.unwrap().reason, "RolloutFailed");
        assert_eq!(state(&d), ("never worked".into(), 1, 0, failed));
        set(&mut d, "good");
        assert!(report(&mut d, 2, RolloutState::Complete).0);
        assert!(!report(&mut d, 2, RolloutState::Complete).0, "nothing new");
        // It worked: what happens now is no failed rollout of this template.
        let event = report(&mut d, 2, RolloutState::Failed).1.unwrap();
        assert_eq!((event.reason.as_str(), state(&d)), ("RolloutFailed", ("good".into(), 2, 0, failed)));

        set(&mut d, "bad");
        assert!(report(&mut d, 2, RolloutState::Failed).1.is_none(), "of the revision before");
        assert_eq!(state(&d), ("bad".into(), 3, 0, progressing));
        let event = report(&mut d, 3, RolloutState::Failed).1.unwrap();
        assert_eq!((event.reason.as_str(), event.object.as_str()), ("RolledBack", "deployment/web"));
        assert_eq!(event.message, "revision 3 failed: crashes; back to revision 2");
        assert_eq!(state(&d), ("good".into(), 4, 3, progressing));
        // A rollback does not lead further back.
        assert_eq!(report(&mut d, 4, RolloutState::Failed).1.unwrap().reason, "RolloutFailed");
        assert_eq!(state(&d), ("good".into(), 4, 3, failed));

        // Who sets the same again wants it.
        set(&mut d, "bad");
        assert_eq!(report(&mut d, 5, RolloutState::Failed).1.unwrap().reason, "RolloutFailed");
        assert!(report(&mut d, 5, RolloutState::Failed).1.is_none(), "told once");
        assert_eq!(state(&d), ("bad".into(), 5, 0, failed));

        d.disable_auto_rollback = true;
        set(&mut d, "worse");
        assert_eq!(report(&mut d, 6, RolloutState::Failed).1.unwrap().reason, "RolloutFailed");
        assert_eq!(state(&d), ("worse".into(), 6, 0, failed));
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
