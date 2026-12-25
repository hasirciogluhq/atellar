use std::time::{Duration, SystemTime};

use atellar_api::system_time;
use atellar_api::v1::{self, RolloutState};

use super::{Changes, from_template, owner, public_addresses, sort_victims};

const PROGRESS_DEADLINE: Duration = Duration::from_secs(300);
/// A container without a readiness probe that crashes on start looks ready until
/// it does.
const SETTLES_AFTER: Duration = Duration::from_secs(5);
/// The same after a restart, longer than what a crash loop takes.
const SETTLES_AFTER_CRASH: Duration = Duration::from_secs(30);
/// A new container that crashed this often fails the rollout.
const MAX_CRASHES: i32 = 3;

/// How long a container is ready, or not ready, without a restart.
fn unchanged(c: &v1::Container, now: SystemTime) -> Duration {
    let since = system_time(&c.status.ready_change_time).max(system_time(&c.meta.create_time));
    now.duration_since(since).unwrap_or_default()
}

/// Whether a container can take the place of an old one.
fn settled(c: &v1::Container, now: SystemTime) -> bool {
    let wait = match c.status.restarts {
        0 if c.spec.readiness_probe.is_set() => Duration::ZERO,
        0 => SETTLES_AFTER,
        _ => SETTLES_AFTER_CRASH,
    };
    c.status.ready && unchanged(c, now) >= wait
}

/// Why a new container fails its rollout.
fn failure(c: &v1::Container, deadline: Duration, now: SystemTime) -> Option<String> {
    let (name, status) = (&c.meta.name, &c.status);
    if status.restarts >= MAX_CRASHES && !settled(c, now) {
        return Some(format!("container {name} crashes again and again, last with exit code {}", status.exit_code));
    }
    let late = !status.ready && unchanged(c, now) >= deadline;
    late.then(|| format!("container {name} is not ready after {}s: {}", deadline.as_secs(), status.message))
}

/// Keeps `replicas` containers of the current revision and replaces old ones as
/// a rolling update: at most `replicas + max_surge` containers exist and at
/// least `replicas - max_unavailable` stay ready. `blocked_by` says whether a
/// container without a node waits for the public ports of an old one: then the
/// old one goes first, one at a time. A failed rollout stops: what is left of
/// the old containers serves until the Hub sets another template.
pub fn deployment<'a>(
    d: &v1::Deployment,
    revision: &str,
    owned: &[&'a v1::Container],
    blocked_by: impl Fn(&v1::Container, &v1::Container) -> bool,
    now: SystemTime,
) -> (Changes<'a>, v1::DeploymentStatus) {
    let replicas = d.replicas.max(0) as usize;
    let unavailable = d.max_unavailable.max(0) as usize;
    let surge = d.max_surge.max((unavailable == 0).into()) as usize;

    let mut changes = Changes::default();
    let ready = owned.iter().filter(|c| c.status.ready).count();
    let (mut current, mut old): (Vec<_>, Vec<_>) = owned.iter().partition(|c| c.revision == revision);
    sort_victims(&mut current);
    sort_victims(&mut old);
    changes.delete.extend(current.drain(..current.len().saturating_sub(replicas)));

    let mut status = v1::DeploymentStatus {
        replicas: owned.len() as i32,
        ready_replicas: ready as i32,
        updated_replicas: current.len() as i32,
        public_addresses: public_addresses(owned),
        rollout: RolloutState::Progressing.into(),
        ..Default::default()
    };
    let deadline = u64::try_from(d.progress_deadline_seconds).ok().filter(|s| *s > 0);
    let deadline = deadline.map_or(PROGRESS_DEADLINE, Duration::from_secs);
    let new = current.iter().filter(|c| settled(c, now)).count();
    let worked = d.history.last().is_some_and(|r| r.worked);
    if old.is_empty() && (worked || new == replicas) {
        status.rollout = RolloutState::Complete.into();
    } else if let Some(why) = current.iter().find_map(|c| failure(c, deadline, now)) {
        status.rollout = RolloutState::Failed.into();
        status.message = why;
        if !old.is_empty() {
            return (changes, status);
        }
    }

    let missing = replicas - current.len();
    let room = (replicas + surge).saturating_sub(current.len() + old.len());
    changes.create.extend((0..missing.min(room)).map(|_| v1::Container {
        revision: revision.to_owned(),
        ..from_template(&d.meta.namespace, owner("deployment", &d.meta.name), &d.template, &d.placement)
    }));

    // Old containers go when they are not ready anyway, or when enough others
    // stay ready.
    let serving = new + old.iter().filter(|c| c.status.ready).count();
    let mut spare = (serving + unavailable).saturating_sub(replicas);
    let mut kept = Vec::new();
    for c in old {
        if c.status.ready {
            if spare == 0 {
                kept.push(c);
                continue;
            }
            spare -= 1;
        }
        changes.delete.push(c);
    }
    if unavailable == 0 && serving >= replicas && changes.delete.is_empty() {
        let mut waiting = current.iter().filter(|c| c.status.node.is_empty());
        changes.delete.extend(waiting.find_map(|new| kept.iter().find(|old| blocked_by(new, old))));
    }
    (changes, status)
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use atellar_api::timestamp;

    use super::super::testing::{container, names};
    use super::*;

    const RUNNING: v1::ContainerPhase = v1::ContainerPhase::Running;

    fn web(replicas: i32, max_surge: i32, max_unavailable: i32) -> v1::Deployment {
        let spec = v1::ContainerSpec { image: "img:b".into(), ..Default::default() };
        v1::Deployment {
            meta: v1::Meta { name: "web".into(), namespace: "ns".into(), ..Default::default() }.into(),
            replicas,
            max_surge,
            max_unavailable,
            template: v1::Template { spec: spec.into(), ..Default::default() }.into(),
            ..Default::default()
        }
    }

    #[test]
    fn rolling_updates() {
        let c = |name, revision, ready| container(name, revision, ready, RUNNING);
        for (name, d, owned, create, delete) in [
            ("scale up from zero", web(3, 1, 0), vec![], 3, &[][..]),
            ("steady", web(2, 1, 0), vec![c("x", "b", true), c("y", "b", true)], 0, &[]),
            ("scale down not ready first", web(1, 1, 0), vec![c("x", "b", true), c("y", "b", false)], 0, &["y"]),
            ("scale down to zero", web(0, 1, 0), vec![c("x", "b", true), c("y", "a", true)], 0, &["x", "y"]),
            ("rollout surges one", web(2, 1, 0), vec![c("x", "a", true), c("y", "a", true)], 1, &[]),
            ("rollout always moves", web(2, 0, 0), vec![c("x", "a", true), c("y", "a", true)], 1, &[]),
            (
                "rollout waits for readiness",
                web(2, 1, 0),
                vec![c("x", "a", true), c("y", "a", true), c("n1", "b", false)],
                0,
                &[],
            ),
            (
                "rollout removes one old when new is ready",
                web(2, 1, 0),
                vec![c("x", "a", true), c("y", "a", true), c("n1", "b", true)],
                0,
                &["y"],
            ),
            (
                "max unavailable deletes without surge",
                web(2, 0, 1),
                vec![c("x", "a", true), c("y", "a", true)],
                0,
                &["y"],
            ),
            ("unready old goes at once", web(2, 1, 0), vec![c("x", "a", false), c("y", "a", true)], 1, &["x"]),
        ] {
            let owned: Vec<_> = owned.iter().collect();
            let (changes, status) = deployment(&d, "b", &owned, |_, _| false, SystemTime::now());
            assert_eq!(
                (changes.create.len(), names(&changes.delete).as_slice()),
                (create, delete.iter().map(|s| s.to_string()).collect::<Vec<_>>().as_slice()),
                "{name}"
            );
            for c in changes.create {
                let got = (c.revision.as_str(), c.owner.as_str(), c.meta.namespace.as_str(), c.spec.image.as_str());
                assert_eq!(got, ("b", "deployment/web", "ns", "img:b"), "{name}");
            }
            assert_eq!(status.replicas as usize, owned.len(), "{name}");
        }
    }

    #[test]
    fn rollouts_settle_or_fail() {
        let now = UNIX_EPOCH + Duration::from_secs(10_000);
        // The seconds since a container became ready, or not, and its restarts.
        let c = |name, revision, ready, secs, restarts| {
            let mut c = container(name, revision, ready, RUNNING);
            let status = c.status.get_or_insert_default();
            status.ready_change_time = timestamp(now - Duration::from_secs(secs)).into();
            (status.restarts, status.exit_code) = (restarts, 7);
            c
        };
        let old = || c("x", "a", true, 9000, 0);
        let crashes = "container n crashes again and again, last with exit code 7";
        let late = "container n is not ready after 300s: ";
        // Whether the revision worked before, the containers, and then the
        // state, the message, how many are created and which go.
        for (name, worked, owned, state, message, create, delete) in [
            ("starts", false, vec![old()], RolloutState::Progressing, "", 1, &[][..]),
            ("not settled", false, vec![old(), c("n", "b", true, 4, 0)], RolloutState::Progressing, "", 0, &[]),
            ("settled", false, vec![old(), c("n", "b", true, 5, 0)], RolloutState::Progressing, "", 0, &["x"]),
            ("done", false, vec![c("n", "b", true, 5, 0)], RolloutState::Complete, "", 0, &[]),
            ("one crash", false, vec![old(), c("n", "b", true, 29, 1)], RolloutState::Progressing, "", 0, &[]),
            ("recovered", false, vec![old(), c("n", "b", true, 30, 3)], RolloutState::Progressing, "", 0, &["x"]),
            ("crashes", false, vec![old(), c("n", "b", false, 1, 3)], RolloutState::Failed, crashes, 0, &[]),
            ("up between crashes", false, vec![old(), c("n", "b", true, 9, 3)], RolloutState::Failed, crashes, 0, &[]),
            ("pulls", false, vec![old(), c("n", "b", false, 299, 0)], RolloutState::Progressing, "", 0, &[]),
            ("never ready", false, vec![old(), c("n", "b", false, 300, 0)], RolloutState::Failed, late, 0, &[]),
            ("the first one fails", false, vec![c("n", "b", false, 1, 3)], RolloutState::Failed, crashes, 0, &[]),
            ("no rollout any more", true, vec![c("n", "b", false, 1, 3)], RolloutState::Complete, "", 0, &[]),
            ("a new value fails", true, vec![old(), c("n", "b", false, 1, 3)], RolloutState::Failed, crashes, 0, &[]),
        ] {
            let history = vec![v1::DeploymentRevision { worked, ..Default::default() }];
            let d = v1::Deployment { history, ..web(1, 1, 0) };
            let owned: Vec<_> = owned.iter().collect();
            let (changes, status) = deployment(&d, "b", &owned, |_, _| false, now);
            assert_eq!((status.rollout, status.message.as_str()), (state.into(), message), "{name}");
            assert_eq!(
                (changes.create.len(), names(&changes.delete)),
                (create, delete.iter().map(|s| (*s).to_owned()).collect()),
                "{name}"
            );
        }
        // A readiness probe tells at once, and the deadline can be set.
        let mut n = c("n", "b", true, 0, 0);
        n.spec.get_or_insert_default().readiness_probe = v1::Probe::default().into();
        let x = old();
        assert_eq!(names(&deployment(&web(1, 1, 0), "b", &[&x, &n], |_, _| false, now).0.delete), ["x"]);
        let d = v1::Deployment { progress_deadline_seconds: 10, ..web(1, 1, 0) };
        let status = deployment(&d, "b", &[&x, &c("n", "b", false, 10, 0)], |_, _| false, now).1;
        assert_eq!(status.rollout, RolloutState::Failed);
    }

    /// With fixed public ports and no free node the old container goes first,
    /// but never a second one before the first replacement is ready.
    #[test]
    fn public_ports_replace_old_before_new() {
        let placed = |name, revision, ready, node: &str| {
            let mut c = container(name, revision, ready, RUNNING);
            let status = c.status.get_or_insert_default();
            node.clone_into(&mut status.node);
            status.public_addresses = if node.is_empty() { vec![] } else { vec![format!("192.0.2.{node}")] };
            c
        };
        let (x, y) = (placed("x", "a", true, "1"), placed("y", "a", true, "2"));
        let waiting = placed("n", "b", false, "");
        for (name, d, owned, blocked, delete) in [
            ("one node", web(1, 1, 0), vec![x.clone(), waiting.clone()], true, &["x"][..]),
            ("waits for something else", web(1, 1, 0), vec![x.clone(), waiting.clone()], false, &[]),
            ("one of two", web(2, 1, 0), vec![x.clone(), y.clone(), waiting.clone()], true, &["y"]),
            (
                "the replacement is not ready yet",
                web(2, 1, 0),
                vec![x.clone(), placed("n1", "b", false, "2"), waiting.clone()],
                true,
                &[],
            ),
            (
                "the replacement is ready",
                web(2, 1, 0),
                vec![x.clone(), placed("n1", "b", true, "2"), waiting.clone()],
                true,
                &["x"],
            ),
        ] {
            let owned: Vec<_> = owned.iter().collect();
            let (changes, status) = deployment(&d, "b", &owned, |_, _| blocked, UNIX_EPOCH + Duration::from_secs(10));
            assert_eq!(names(&changes.delete), delete, "{name}");
            let addresses = if owned.len() == 3 { &["192.0.2.1", "192.0.2.2"][..] } else { &["192.0.2.1"] };
            assert_eq!(status.public_addresses, addresses, "{name}");
        }
    }
}
