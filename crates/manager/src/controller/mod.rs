//! Turns workloads into containers (pure). Each controller gets one workload
//! and the containers it owns and returns what to create and delete plus the
//! workload's status; the reconciler names, schedules, addresses and stores the
//! result.

mod adopt;
mod cronjobs;
mod daemonsets;
mod deployments;
mod jobs;
mod nodes;

use std::cmp::Reverse;
use std::collections::BTreeSet;

use atellar_api::v1::{self, ContainerPhase};

pub use adopt::adopt;
pub use cronjobs::cron_job;
pub use daemonsets::daemon_set;
pub use deployments::deployment;
pub use jobs::job;
pub use nodes::{DEFAULT_LEASE, Liveness, Member, movable};

/// What a workload wants changed.
#[derive(Debug, Default)]
pub struct Changes<'a> {
    /// Containers without a name; those of DaemonSets come with their node.
    pub create: Vec<v1::Container>,
    pub delete: Vec<&'a v1::Container>,
}

/// The owner reference a workload stamps on what it creates.
pub fn owner(kind: &str, name: &str) -> String {
    format!("{kind}/{name}")
}

/// Splits an owner reference into kind and name.
pub fn split_owner(owner: &str) -> (&str, &str) {
    owner.split_once('/').unwrap_or((owner, ""))
}

/// Whether a container ran to its end and is only kept for inspection.
pub fn finished(c: &v1::Container) -> bool {
    c.status.phase == ContainerPhase::Succeeded || c.status.phase == ContainerPhase::Failed
}

fn from_template(namespace: &str, owner: String, t: &v1::Template, p: &v1::Placement) -> v1::Container {
    v1::Container {
        meta: v1::Meta { namespace: namespace.to_owned(), labels: t.labels.clone(), ..Default::default() }.into(),
        spec: t.spec.clone(),
        placement: p.clone().into(),
        failure_policy: v1::FailurePolicy::Reschedule.into(),
        owner,
        ..Default::default()
    }
}

/// Where the public ports of running containers are reached.
fn public_addresses(containers: &[&v1::Container]) -> Vec<String> {
    let running = containers.iter().filter(|c| c.status.phase == ContainerPhase::Running);
    let addresses: BTreeSet<_> = running.flat_map(|c| &c.status.public_addresses).cloned().collect();
    addresses.into_iter().collect()
}

/// Orders containers for deletion: not ready first, then by descending name.
fn sort_victims(containers: &mut [&v1::Container]) {
    containers.sort_by_key(|c| (c.status.ready, Reverse(c.meta.name.as_str())));
}

#[cfg(test)]
mod testing {
    use super::*;

    pub fn container(name: &str, revision: &str, ready: bool, phase: ContainerPhase) -> v1::Container {
        v1::Container {
            meta: v1::Meta { name: name.into(), ..Default::default() }.into(),
            revision: revision.into(),
            spec: v1::ContainerSpec { image: format!("img:{revision}"), ..Default::default() }.into(),
            status: v1::ContainerStatus { ready, phase: phase.into(), ..Default::default() }.into(),
            ..Default::default()
        }
    }

    pub fn names(containers: &[&v1::Container]) -> Vec<String> {
        containers.iter().map(|c| c.meta.name.clone()).collect()
    }
}
