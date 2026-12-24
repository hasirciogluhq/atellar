//! Picks the node for a container.

use std::cmp::Reverse;
use std::collections::HashMap;

use atellar_api::{EnumValue, v1::RuntimeClass};
use buffa::Map;

/// No node satisfies the request; the container stays pending.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("no node fits")]
pub struct NoNode;

/// A schedulable node with what is still free on it.
#[derive(Clone, Copy, Debug)]
pub struct Node<'a> {
    pub name: &'a str,
    pub labels: &'a Map<String, String>,
    pub free_cpu_millis: i64,
    pub free_memory_bytes: i64,
    pub runtime_classes: &'a [EnumValue<RuntimeClass>],
}

/// What a container needs.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    pub cpu_millis: i64,
    pub memory_bytes: i64,
    pub node_selector: &'a Map<String, String>,
    pub runtime_class: EnumValue<RuntimeClass>,
    /// Containers of the same owner per node, to spread replicas.
    pub siblings: &'a HashMap<String, usize>,
}

/// The index of the best node: fewest siblings, then most free memory, then
/// name. The caller subtracts the request from the chosen node when it places
/// several containers in one pass.
pub fn pick(nodes: &[Node<'_>], r: &Request<'_>) -> Result<usize, NoNode> {
    let fits = |n: &Node<'_>| {
        atellar_store::matches(r.node_selector, n.labels)
            && n.free_cpu_millis >= r.cpu_millis
            && n.free_memory_bytes >= r.memory_bytes
            && (r.runtime_class == RuntimeClass::Unspecified || n.runtime_classes.contains(&r.runtime_class))
    };
    let rank = |n: &Node<'_>| (r.siblings.get(n.name).copied().unwrap_or(0), Reverse(n.free_memory_bytes));
    let fitting = nodes.iter().enumerate().filter(|(_, n)| fits(n));
    fitting.min_by_key(|(_, n)| (rank(n), n.name)).map(|(i, _)| i).ok_or(NoNode)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn siblings<const N: usize>(entries: [(&str, usize); N]) -> HashMap<String, usize> {
        entries.map(|(node, n)| (node.to_owned(), n)).into()
    }

    #[test]
    fn picks() {
        let zone = Map::from_iter([("zone".to_owned(), "x".to_owned())]);
        let (any, alone) = (Map::default(), siblings([]));
        let gvisor = [RuntimeClass::Gvisor.into()];
        let node = |name, free_cpu_millis, gib: i64, labels, runtime_classes| Node {
            name,
            labels,
            free_cpu_millis,
            free_memory_bytes: gib << 30,
            runtime_classes,
        };
        let nodes =
            [node("a", 1000, 1, &zone, &[][..]), node("c", 4000, 4, &zone, &[]), node("b", 4000, 4, &any, &gvisor)];
        let req = Request {
            cpu_millis: 0,
            memory_bytes: 0,
            node_selector: &any,
            runtime_class: RuntimeClass::Unspecified.into(),
            siblings: &alone,
        };
        for (name, req, want) in [
            ("most free memory, then name", req, Some("b")),
            ("selector", Request { node_selector: &zone, ..req }, Some("c")),
            ("spread beats free memory", Request { siblings: &siblings([("b", 1), ("c", 1)]), ..req }, Some("a")),
            ("fewest siblings", Request { siblings: &siblings([("a", 2), ("b", 2), ("c", 1)]), ..req }, Some("c")),
            ("cpu does not fit", Request { cpu_millis: 2000, node_selector: &zone, ..req }, Some("c")),
            ("runtime class", Request { runtime_class: gvisor[0], node_selector: &any, ..req }, Some("b")),
            ("runtime class elsewhere", Request { runtime_class: gvisor[0], node_selector: &zone, ..req }, None),
            ("exact fit", Request { cpu_millis: 4000, memory_bytes: 4 << 30, ..req }, Some("b")),
            ("nothing fits", Request { memory_bytes: 8 << 30, ..req }, None),
        ] {
            assert_eq!(pick(&nodes, &req).map(|i| nodes[i].name).ok(), want, "{name}");
        }
    }
}
