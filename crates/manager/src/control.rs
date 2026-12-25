//! Runs every controller for one reconcile pass (pure).

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::SystemTime;

use atellar_api::v1::__buffa::oneof::env_var;
use atellar_api::v1::{self, ContainerPhase, RolloutState};
use atellar_api::{ResourceKind, resource};
use atellar_auth::fingerprint;
use atellar_stream::{Items, object_key};

use crate::controller::{cron_job, daemon_set, deployment, job, owner, split_owner};
use crate::feeds::identity;
use crate::place::Nodes;
use crate::view::{Hub, named};

const NAME_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";

/// Starts, stops and prunes the Jobs of CronJobs among `jobs`. Returns the
/// started ones.
pub fn run_cron_jobs(
    cluster: &str,
    hub: &Hub<'_>,
    jobs: &mut Vec<Cow<'_, v1::Job>>,
    now: SystemTime,
    statuses: &mut Items,
) -> Vec<v1::Job> {
    let mut started = Vec::new();
    for cj in &hub.cron_jobs {
        let (namespace, name) = named(&cj.meta);
        let owner = owner("cronjob", name);
        let mine = |j: &v1::Job| j.owner == owner && j.meta.namespace == namespace;
        let owned: Vec<&v1::Job> = jobs.iter().map(|j| &**j).filter(|j| mine(j)).collect();
        let runs = match cron_job(cj, &owned, now) {
            Ok(runs) => runs,
            Err(e) => {
                tracing::warn!(namespace, name, "cronjob: {e:#}");
                continue;
            }
        };
        put_status(statuses, "cron_jobs", &cj.meta, |meta| v1::CronJob {
            meta: meta.into(),
            status: runs.status.into(),
            ..Default::default()
        });
        // The Hub's Jobs are deleted there; here only their containers go.
        jobs.retain(|j| !(mine(j) && runs.prune.contains(&j.meta.name)));
        for stopped in runs.stop {
            if let Some(j) = jobs.iter_mut().find(|j| named(&j.meta) == named(&stopped.meta)) {
                *j = Cow::Owned(stopped);
            }
        }
        if let Some(mut job) = runs.create.filter(|new| jobs.iter().all(|j| named(&j.meta) != named(&new.meta))) {
            job.status = v1::JobStatus { cluster: cluster.to_owned(), ..Default::default() }.into();
            jobs.push(Cow::Owned(job.clone()));
            started.push(job);
        }
    }
    started
}

/// What the controllers want changed.
#[derive(Default)]
pub struct Wanted<'a> {
    /// New containers, named and pending.
    pub create: Vec<v1::Container>,
    /// Standalone containers changed in the Hub.
    pub update: Vec<v1::Container>,
    pub delete: Vec<&'a v1::Container>,
    /// The status of every Job by [`job_key`].
    pub jobs: HashMap<String, v1::JobStatus>,
    /// The status of every workload for the Hub.
    pub statuses: Items,
    /// A rollout waits for time to pass.
    pub rolling: bool,
}

/// Tells Jobs with the same name apart.
pub fn job_key(meta: &v1::Meta) -> String {
    format!("{}/{}/{}", meta.namespace, meta.name, meta.id)
}

/// Runs the controllers over all workloads. Only for a complete Hub state, so
/// nothing is deleted for lack of knowledge.
pub fn control<'a>(
    cluster: &str,
    hub: &Hub<'_>,
    key: &[u8],
    nodes: &[Arc<v1::Node>],
    containers: &'a [Arc<v1::Container>],
    jobs: &[Cow<'_, v1::Job>],
    now: SystemTime,
) -> Wanted<'a> {
    let mut wanted = Wanted::default();
    let mut owned: HashMap<String, Vec<&v1::Container>> = HashMap::new();
    let mut standalone = HashMap::new();
    for c in containers {
        if c.owner.is_empty() {
            standalone.insert(named(&c.meta), &**c);
        } else {
            owned.entry(format!("{}/{}", c.meta.namespace, c.owner)).or_default().push(c);
        }
    }
    let mut take = |kind: &str, meta: &v1::Meta| {
        owned.remove(&format!("{}/{}", meta.namespace, owner(kind, &meta.name))).unwrap_or_default()
    };

    for want in &hub.containers {
        let new = v1::Container {
            meta: v1::Meta { labels: want.meta.labels.clone(), ..identity(&want.meta) }.into(),
            status: Default::default(),
            ..v1::Container::clone(want)
        };
        match standalone.remove(&named(&want.meta)) {
            None => wanted.create.push(new),
            // Other public ports may need another node.
            Some(old) if old.spec.public_ports != new.spec.public_ports => {
                wanted.delete.push(old);
                wanted.create.push(new);
            }
            Some(old) => {
                let new = v1::Container {
                    meta: v1::Meta { labels: new.meta.labels.clone(), ..v1::Meta::clone(&old.meta) }.into(),
                    status: old.status.clone(),
                    ..new
                };
                if new != *old {
                    wanted.update.push(new);
                }
            }
        }
    }
    let occupied = Nodes::new(hub, nodes, containers.iter().map(|c| &**c));
    let mut named_after_owner = Vec::new();
    for d in &hub.deployments {
        // Until the Hub recorded a revision, the containers stay as they are.
        let owned = take("deployment", &d.meta);
        let Some(recorded) = d.history.last() else { continue };
        let revision = revision(&recorded.hash, d, hub, key);
        let (changes, mut status) = deployment(d, &revision, &owned, |new, old| occupied.blocked_by(new, old), now);
        status.revision = recorded.revision;
        wanted.rolling |= status.rollout == RolloutState::Progressing;
        named_after_owner.extend(changes.create);
        wanted.delete.extend(changes.delete);
        put_status(&mut wanted.statuses, "deployments", &d.meta, |meta| v1::Deployment {
            meta: meta.into(),
            status: status.into(),
            ..Default::default()
        });
    }
    for ds in &hub.daemon_sets {
        let (changes, status) = daemon_set(ds, nodes, &take("daemonset", &ds.meta));
        named_after_owner.extend(changes.create);
        wanted.delete.extend(changes.delete);
        put_status(&mut wanted.statuses, "daemon_sets", &ds.meta, |meta| v1::DaemonSet {
            meta: meta.into(),
            status: status.into(),
            ..Default::default()
        });
    }
    for j in jobs {
        let (changes, mut status) = job(j, &take("job", &j.meta), now);
        named_after_owner.extend(changes.create);
        wanted.delete.extend(changes.delete);
        cluster.clone_into(&mut status.cluster);
        wanted.jobs.insert(job_key(&j.meta), status.clone());
        put_status(&mut wanted.statuses, "jobs", &j.meta, |meta| v1::Job {
            meta: meta.into(),
            spec: j.spec.clone(),
            owner: j.owner.clone(),
            status: status.into(),
            ..Default::default()
        });
    }
    // Their owner is gone, or they were deleted in the Hub.
    wanted.delete.extend(owned.into_values().flatten());
    wanted.delete.extend(standalone.into_values());

    for c in &mut named_after_owner {
        let suffix: String = (0..5).map(|_| char::from(NAME_CHARS[rand::random_range(0..NAME_CHARS.len())])).collect();
        c.meta.get_or_insert_default().name = format!("{}-{suffix}", split_owner(&c.owner).1);
    }
    wanted.create.extend(named_after_owner);
    for c in &mut wanted.create {
        let status = c.status.get_or_insert_default();
        cluster.clone_into(&mut status.cluster);
        status.phase = ContainerPhase::Pending.into();
    }
    wanted
}

/// The revision of the containers of a Deployment: its template and the values
/// they get from Configs and Secrets as env vars. A container reads those only
/// when it starts, so new values are rolled out like a new template.
fn revision(template: &str, d: &v1::Deployment, hub: &Hub<'_>, key: &[u8]) -> String {
    let namespace = d.meta.namespace.as_str();
    let mut values = Vec::new();
    for var in &d.template.spec.env {
        let (reference, data): (_, Option<BTreeMap<&str, &[u8]>>) = match &var.source {
            Some(env_var::Source::Config(r)) => {
                let config = hub.configs.get(&(namespace, r.name.as_str()));
                (r, config.map(|c| c.data.iter().map(|(k, v)| (k.as_str(), v.as_bytes())).collect()))
            }
            Some(env_var::Source::Secret(r)) => {
                let secret = hub.secrets.get(&(namespace, r.name.as_str()));
                (r, secret.map(|s| s.data.iter().map(|(k, v)| (k.as_str(), v.as_slice())).collect()))
            }
            _ => continue,
        };
        let used = data.into_iter().flatten().filter(|(k, _)| reference.key.is_empty() || reference.key == *k);
        for (name, value) in used {
            for part in [name.as_bytes(), value] {
                values.extend((part.len() as u64).to_be_bytes());
                values.extend(part);
            }
        }
        // Tells the values of one env var from those of the next.
        values.push(0);
    }
    if values.is_empty() { template.to_owned() } else { format!("{template}-{}", fingerprint(key, &values)) }
}

/// Adds the status of a workload, which the Hub gets without its spec.
fn put_status<T: Into<ResourceKind>>(
    statuses: &mut Items,
    kind: &str,
    meta: &v1::Meta,
    workload: impl FnOnce(v1::Meta) -> T,
) {
    statuses.insert(object_key(kind, meta), resource(workload(identity(meta))).into());
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use atellar_api::v1::JobPhase;

    use super::*;

    fn meta(name: &str) -> v1::Meta {
        v1::Meta { namespace: "web".into(), name: name.into(), ..Default::default() }
    }

    fn container(name: &str, owner: &str, image: &str) -> v1::Container {
        v1::Container {
            meta: meta(name).into(),
            owner: owner.into(),
            spec: v1::ContainerSpec { image: image.into(), ..Default::default() }.into(),
            status: v1::ContainerStatus { node: "n1".into(), ..Default::default() }.into(),
            ..Default::default()
        }
    }

    #[test]
    fn containers_follow_their_workloads() {
        let resources: Vec<Arc<v1::Resource>> = [
            resource(v1::Deployment {
                meta: meta("api").into(),
                replicas: 2,
                history: vec![v1::DeploymentRevision::default()],
                ..Default::default()
            }),
            // Without a revision yet: its containers stay as they are.
            resource(v1::Deployment { meta: meta("new").into(), ..Default::default() }),
            resource(container("same", "", "a")),
            resource(container("changed", "", "b")),
            resource(container("fresh", "", "a")),
        ]
        .into_iter()
        .map(Arc::new)
        .collect();
        let hub = Hub::new(&resources);
        let containers = [
            container("api-1", "deployment/api", "a"),
            container("new-1", "deployment/new", "a"),
            container("orphan", "deployment/gone", "a"),
            container("same", "", "a"),
            container("changed", "", "a"),
            container("deleted", "", "a"),
        ]
        .map(Arc::new);
        let wanted = control("eu", &hub, b"key", &[], &containers, &[], UNIX_EPOCH);

        let mut deleted: Vec<_> = wanted.delete.iter().map(|c| c.meta.name.as_str()).collect();
        deleted.sort_unstable();
        assert_eq!(deleted, ["deleted", "orphan"]);
        let updated: Vec<_> = wanted.update.iter().map(|c| (&*c.meta.name, &*c.spec.image, &*c.status.node)).collect();
        assert_eq!(updated, [("changed", "b", "n1")]);
        let [fresh, replica] = &wanted.create[..] else { panic!("{:?}", wanted.create) };
        assert_eq!(fresh.meta.name, "fresh");
        assert_eq!(replica.meta.name.strip_prefix("api-").map(str::len), Some(5), "{}", replica.meta.name);
        for c in &wanted.create {
            assert!(c.status.phase == ContainerPhase::Pending && c.status.cluster == "eu", "{c:?}");
            assert_eq!(c.status.node, "");
        }
        assert_eq!(wanted.statuses.keys().collect::<Vec<_>>(), ["deployments/web/api"]);
    }

    #[test]
    fn env_values_are_part_of_the_revision() {
        let reference = |name: &str, key: &str| v1::KeyRef { name: name.into(), key: key.into(), ..Default::default() };
        let hub = |a: &str, b: &str| {
            let data = |value: &str| [("a".to_owned(), value.to_owned()), ("b".to_owned(), b.to_owned())];
            let secret = data(a).map(|(k, v)| (k, v.into_bytes())).into_iter().collect();
            [
                resource(v1::Config {
                    meta: meta("app").into(),
                    data: data(a).into_iter().collect(),
                    ..Default::default()
                }),
                resource(v1::Secret { meta: meta("app").into(), data: secret, ..Default::default() }),
            ]
            .map(Arc::new)
        };
        let of = |source: env_var::Source, objects: &[Arc<v1::Resource>]| {
            let env = vec![v1::EnvVar { source: Some(source), ..Default::default() }];
            let spec = v1::ContainerSpec { env, ..Default::default() };
            let template = v1::Template { spec: spec.into(), ..Default::default() };
            let d = v1::Deployment { meta: meta("api").into(), template: template.into(), ..Default::default() };
            revision("hash", &d, &Hub::new(objects), b"key")
        };
        let config = |key: &str| env_var::Source::Config(reference("app", key).into());
        let secret = |key: &str| env_var::Source::Secret(reference("app", key).into());
        assert_eq!(of(env_var::Source::Value("x".into()), &hub("1", "1")), "hash");
        for (name, source, changes) in [
            ("whole config", config(""), [true, true]),
            ("whole secret", secret(""), [true, true]),
            ("one key", config("a"), [true, false]),
            ("one secret key", secret("a"), [true, false]),
        ] {
            let first = of(source.clone(), &hub("1", "1"));
            assert_eq!(first, of(source.clone(), &hub("1", "1")), "{name}");
            let changed = [("2", "1"), ("1", "2")].map(|(a, b)| of(source.clone(), &hub(a, b)) != first);
            assert_eq!(changed, changes, "{name}");
        }
    }

    #[test]
    fn cron_jobs_run_as_jobs() {
        let minutes = |m: u64| UNIX_EPOCH + Duration::from_secs(60 * m);
        let job = |name: &str, phase: JobPhase| {
            Cow::Owned(v1::Job {
                meta: meta(name).into(),
                owner: "cronjob/tick".into(),
                status: v1::JobStatus { phase: phase.into(), ..Default::default() }.into(),
                ..Default::default()
            })
        };
        let cron = v1::CronJob { meta: meta("tick").into(), schedule: "*/10 * * * *".into(), ..Default::default() };
        let broken = v1::CronJob { meta: meta("broken").into(), schedule: "never".into(), ..Default::default() };
        let replace = v1::ConcurrencyPolicy::Replace.into();
        let resources: Vec<Arc<v1::Resource>> =
            [resource(broken), resource(v1::CronJob { concurrency_policy: replace, ..cron })]
                .into_iter()
                .map(Arc::new)
                .collect();
        let hub = Hub::new(&resources);
        let mut jobs: Vec<_> = (1..=4).map(|i| job(&format!("tick-{i}"), JobPhase::Succeeded)).collect();
        jobs.push(job("tick-10", JobPhase::Running));
        let mut statuses = Items::new();
        let started = run_cron_jobs("eu", &hub, &mut jobs, minutes(21), &mut statuses);
        assert_eq!(started.iter().map(|j| j.meta.name.as_str()).collect::<Vec<_>>(), ["tick-20"]);
        // A pass before the Hub knows the schedule time starts nothing.
        assert!(run_cron_jobs("eu", &hub, &mut jobs, minutes(21), &mut statuses).is_empty());

        let containers = [container("a", "job/tick-1", ""), container("b", "job/tick-10", "")].map(Arc::new);
        let wanted = control("eu", &hub, b"key", &[], &containers, &jobs, minutes(21));
        statuses.extend(wanted.statuses);
        let mut deleted: Vec<_> = wanted.delete.iter().map(|c| c.meta.name.as_str()).collect();
        deleted.sort_unstable();
        assert_eq!(deleted, ["a", "b"], "of the pruned and of the replaced run");
        assert_eq!(wanted.create.iter().map(|c| c.owner.as_str()).collect::<Vec<_>>(), ["job/tick-20"]);
        let mut keys: Vec<_> = statuses.keys().map(String::as_str).collect();
        keys.sort_unstable();
        // Of the finished runs the last three stay.
        let kept = ["jobs/web/tick-10", "jobs/web/tick-20", "jobs/web/tick-3", "jobs/web/tick-4"];
        assert_eq!(keys, [&["cron_jobs/web/tick"][..], &kept].concat());
        assert_eq!(wanted.jobs["web/tick-10/"].phase, JobPhase::Failed);
    }
}
