use std::collections::HashMap;
use std::sync::Arc;

use atellar_api::v1::{self, NodeState};
use atellar_store::matches;

use super::{Changes, from_template, owner, public_addresses, sort_victims};

/// Keeps one container on every node matching the node selector, with public
/// ports only on those that others can reach at them. Containers on
/// lost nodes are kept (they never move) and outdated containers are replaced
/// one node at a time.
pub fn daemon_set<'a>(
    ds: &v1::DaemonSet,
    nodes: &[Arc<v1::Node>],
    owned: &[&'a v1::Container],
) -> (Changes<'a>, v1::DaemonSetStatus) {
    let mut by_node: HashMap<&str, Vec<&v1::Container>> = HashMap::new();
    for c in owned {
        by_node.entry(&c.status.node).or_default().push(c);
    }
    let mut changes = Changes::default();
    let mut status = v1::DaemonSetStatus { public_addresses: public_addresses(owned), ..Default::default() };
    let private = ds.template.spec.public_ports.is_empty();
    let selected =
        |n: &&Arc<v1::Node>| matches(&ds.placement.node_selector, &n.meta.labels) && (private || n.is_public());
    let mut outdated = Vec::new();
    for n in nodes.iter().filter(selected) {
        let mut containers = by_node.remove(n.meta.name.as_str()).unwrap_or_default();
        if n.status.state == NodeState::Lost {
            continue;
        }
        status.desired += 1;
        sort_victims(&mut containers);
        let Some(keep) = containers.pop() else {
            changes.create.push(v1::Container {
                failure_policy: v1::FailurePolicy::Stay.into(),
                status: v1::ContainerStatus { node: n.meta.name.clone(), ..Default::default() }.into(),
                ..from_template(&ds.meta.namespace, owner("daemonset", &ds.meta.name), &ds.template, &ds.placement)
            });
            continue;
        };
        changes.delete.extend(containers);
        status.ready += i32::from(keep.status.ready);
        if keep.spec != ds.template.spec || keep.meta.labels != ds.template.labels {
            outdated.push(keep);
        }
    }
    // On nodes that are gone or no longer match.
    changes.delete.extend(by_node.into_values().flatten());
    sort_victims(&mut outdated);
    if status.ready == status.desired {
        changes.delete.extend(outdated.first());
    }
    (changes, status)
}

#[cfg(test)]
mod tests {
    use super::super::testing::{container, names};
    use super::*;
    const RUNNING: v1::ContainerPhase = v1::ContainerPhase::Running;

    const LOST: NodeState = NodeState::Lost;
    const READY: NodeState = NodeState::Ready;

    #[test]
    fn one_per_node() {
        let node = |name: &str, state: NodeState, edge: bool| {
            let labels = edge.then(|| ("edge".to_owned(), "true".to_owned())).into_iter().collect();
            Arc::new(v1::Node {
                meta: v1::Meta { name: name.into(), labels, ..Default::default() }.into(),
                status: v1::NodeStatus { state: state.into(), ..Default::default() }.into(),
                ..Default::default()
            })
        };
        let on = |name, node: &str, image, ready| {
            let mut c = container(name, image, ready, RUNNING);
            c.status.get_or_insert_default().node = node.into();
            c
        };
        let selector = [("edge".to_owned(), "true".to_owned())].into_iter().collect();
        let spec = v1::ContainerSpec { image: "img:b".into(), ..Default::default() };
        let ds = v1::DaemonSet {
            meta: v1::Meta { name: "dns".into(), namespace: "sys".into(), ..Default::default() }.into(),
            template: v1::Template { spec: spec.into(), ..Default::default() }.into(),
            placement: v1::Placement { node_selector: selector, ..Default::default() }.into(),
            ..Default::default()
        };
        for (name, nodes, owned, create, delete, desired) in [
            (
                "creates on matching nodes",
                vec![node("a", READY, true), node("b", READY, false)],
                vec![],
                &["a"][..],
                &[][..],
                1,
            ),
            ("keeps lost node container", vec![node("a", LOST, true)], vec![on("x", "a", "b", false)], &[], &[], 0),
            (
                "removes from unmatched node",
                vec![node("a", READY, false)],
                vec![on("x", "a", "b", true)],
                &[],
                &["x"],
                0,
            ),
            (
                "dedups per node",
                vec![node("a", READY, true)],
                vec![on("x", "a", "b", true), on("y", "a", "b", false)],
                &[],
                &["y"],
                1,
            ),
            (
                "replaces one outdated when all ready",
                vec![node("a", READY, true), node("b", READY, true)],
                vec![on("x", "a", "a", true), on("y", "b", "a", true)],
                &[],
                &["y"],
                2,
            ),
            (
                "waits while one is unavailable",
                vec![node("a", READY, true), node("b", READY, true)],
                vec![on("x", "a", "a", true), on("y", "b", "b", false)],
                &[],
                &[],
                2,
            ),
            (
                "waits while one is missing",
                vec![node("a", READY, true), node("b", READY, true)],
                vec![on("x", "a", "a", true)],
                &["b"],
                &[],
                2,
            ),
        ] {
            let owned: Vec<_> = owned.iter().collect();
            let (changes, status) = daemon_set(&ds, &nodes, &owned);
            let created: Vec<_> = changes.create.iter().map(|c| c.status.node.as_str()).collect();
            assert_eq!(
                (created.as_slice(), names(&changes.delete)),
                (create, delete.iter().map(|s| s.to_string()).collect()),
                "{name}"
            );
            assert_eq!(status.desired, desired, "{name}");
            assert!(changes.create.iter().all(|c| !super::super::movable(c)), "{name}");
        }
    }

    #[test]
    fn public_ports_need_a_public_node() {
        let node = |name: &str, label: &str, public_ip: &str| {
            let labels = [(v1::Node::PUBLIC_LABEL.to_owned(), label.to_owned())].into_iter().collect();
            Arc::new(v1::Node {
                meta: v1::Meta { name: name.into(), labels, ..Default::default() }.into(),
                status: v1::NodeStatus { public_ip: public_ip.into(), ..Default::default() }.into(),
                ..Default::default()
            })
        };
        let nodes = [node("a", "true", "192.0.2.1"), node("b", "false", "192.0.2.2"), node("natted", "true", "")];
        for (ports, want) in [(0, &["a", "b", "natted"][..]), (1, &["a"])] {
            let port = v1::PublicPort { port: 80, ..Default::default() };
            let spec = v1::ContainerSpec { public_ports: vec![port; ports], ..Default::default() };
            let template = v1::Template { spec: spec.into(), ..Default::default() };
            let (changes, status) =
                daemon_set(&v1::DaemonSet { template: template.into(), ..Default::default() }, &nodes, &[]);
            let on: Vec<_> = changes.create.iter().map(|c| c.status.node.as_str()).collect();
            assert_eq!((on.as_slice(), status.desired as usize), (want, want.len()));
        }
    }
}
