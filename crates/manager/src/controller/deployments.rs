use atellar_api::v1;

use super::{Changes, from_template, owner, sort_victims};

/// Keeps `replicas` containers of the current revision and replaces old ones as
/// a rolling update: at most `replicas + max_surge` containers exist and at
/// least `replicas - max_unavailable` stay ready. `None` until the Hub recorded
/// a revision.
pub fn deployment<'a>(d: &v1::Deployment, owned: &[&'a v1::Container]) -> Option<(Changes<'a>, v1::DeploymentStatus)> {
    let revision = &d.history.last()?.hash;
    let replicas = d.replicas.max(0) as usize;
    let unavailable = d.max_unavailable.max(0) as usize;
    let surge = d.max_surge.max((unavailable == 0).into()) as usize;

    let mut changes = Changes::default();
    let ready = owned.iter().filter(|c| c.status.ready).count();
    let (mut current, mut old): (Vec<_>, Vec<_>) = owned.iter().partition(|c| c.revision == *revision);
    sort_victims(&mut current);
    sort_victims(&mut old);
    changes.delete.extend(current.drain(..current.len().saturating_sub(replicas)));

    let missing = replicas - current.len();
    let room = (replicas + surge).saturating_sub(current.len() + old.len());
    changes.create.extend((0..missing.min(room)).map(|_| v1::Container {
        revision: revision.clone(),
        ..from_template(&d.meta.namespace, owner("deployment", &d.meta.name), &d.template, &d.placement)
    }));

    // Old containers go when they are not ready anyway, or when enough others
    // stay ready.
    let mut spare = (ready + unavailable).saturating_sub(replicas);
    for c in old {
        if c.status.ready {
            if spare == 0 {
                break;
            }
            spare -= 1;
        }
        changes.delete.push(c);
    }
    let status = v1::DeploymentStatus {
        replicas: owned.len() as i32,
        ready_replicas: ready as i32,
        updated_replicas: current.len() as i32,
        ..Default::default()
    };
    Some((changes, status))
}

#[cfg(test)]
mod tests {
    use super::super::testing::{container, names};
    use super::*;

    const RUNNING: v1::ContainerPhase = v1::ContainerPhase::Running;

    fn web(replicas: i32, max_surge: i32, max_unavailable: i32) -> v1::Deployment {
        let revision =
            |revision, hash: &str| v1::DeploymentRevision { revision, hash: hash.into(), ..Default::default() };
        let spec = v1::ContainerSpec { image: "img:b".into(), ..Default::default() };
        v1::Deployment {
            meta: v1::Meta { name: "web".into(), namespace: "ns".into(), ..Default::default() }.into(),
            replicas,
            max_surge,
            max_unavailable,
            template: v1::Template { spec: spec.into(), ..Default::default() }.into(),
            history: vec![revision(1, "a"), revision(2, "b")],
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
            let (changes, status) = deployment(&d, &owned).unwrap();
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
    fn waits_for_a_revision() {
        assert!(deployment(&v1::Deployment { replicas: 1, ..Default::default() }, &[]).is_none());
    }
}
