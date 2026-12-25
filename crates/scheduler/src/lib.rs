//! Picks the node for a container.

use std::cmp::Reverse;
use std::collections::HashMap;

use atellar_api::EnumValue;
use atellar_api::v1::{self, PublicPort, RuntimeClass};
use buffa::Map;

/// No node satisfies the request; the container stays pending.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum NoNode {
    #[error("no node fits")]
    Fits,
    #[error("public ports need a node labeled {}=true, and none is ready", v1::Node::PUBLIC_LABEL)]
    Public,
    #[error("no node labeled {}=true has a public address: they are behind NAT", v1::Node::PUBLIC_LABEL)]
    PublicAddress,
    #[error("no public node fits")]
    FitsPublic,
    #[error("public port {port} is taken by {by} on {node}, and no other public node is free")]
    Taken { port: String, by: String, node: String },
}

/// A public port in use on a node.
#[derive(Clone, Debug)]
pub struct Taken {
    pub port: PublicPort,
    pub by: String,
}

/// A schedulable node with what is still free on it.
#[derive(Clone, Debug)]
pub struct Node<'a> {
    pub name: &'a str,
    pub labels: &'a Map<String, String>,
    pub free_cpu_millis: i64,
    pub free_memory_bytes: i64,
    pub runtime_classes: &'a [EnumValue<RuntimeClass>],
    /// Labeled to run containers with public ports.
    pub public: bool,
    /// Others can reach it, unlike a node behind NAT.
    pub public_address: bool,
    pub taken: Vec<Taken>,
}

impl Node<'_> {
    /// What uses one of `ports` already.
    pub fn conflict(&self, ports: &[PublicPort]) -> Option<&Taken> {
        self.taken.iter().find(|t| ports.iter().any(|p| p.overlaps(&t.port)))
    }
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
    pub public_ports: &'a [PublicPort],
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
    let best = |fits: &dyn Fn(&Node<'_>) -> bool| {
        let fitting = nodes.iter().enumerate().filter(|(_, n)| fits(n));
        fitting.min_by_key(|(_, n)| (rank(n), n.name)).map(|(i, _)| i)
    };
    if r.public_ports.is_empty() {
        return best(&fits).ok_or(NoNode::Fits);
    }
    let public = |n: &Node<'_>| n.public && n.public_address;
    best(&|n| public(n) && fits(n) && n.conflict(r.public_ports).is_none()).ok_or_else(|| {
        let busy = nodes.iter().filter(|n| public(n) && fits(n));
        if let Some((node, taken)) = busy.filter_map(|n| Some((n, n.conflict(r.public_ports)?))).next() {
            return NoNode::Taken { port: taken.port.to_string(), by: taken.by.clone(), node: node.name.to_owned() };
        }
        match (nodes.iter().any(|n| n.public), nodes.iter().any(public)) {
            (false, _) => NoNode::Public,
            (_, false) => NoNode::PublicAddress,
            _ => NoNode::FitsPublic,
        }
    })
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
            public: false,
            public_address: false,
            taken: Vec::new(),
        };
        let nodes =
            [node("a", 1000, 1, &zone, &[][..]), node("c", 4000, 4, &zone, &[]), node("b", 4000, 4, &any, &gvisor)];
        let req = Request {
            cpu_millis: 0,
            memory_bytes: 0,
            node_selector: &any,
            runtime_class: RuntimeClass::Unspecified.into(),
            siblings: &alone,
            public_ports: &[],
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

    #[test]
    fn public_ports() {
        let port = |port, end_port, protocol: v1::Protocol| PublicPort {
            port,
            end_port,
            protocol: protocol.into(),
            ..Default::default()
        };
        let (tcp, udp) = (v1::Protocol::Tcp, v1::Protocol::Udp);
        let (any, alone) = (Map::default(), siblings([]));
        let node = |name, gib: i64, public, public_address, taken: &[PublicPort]| Node {
            name,
            labels: &any,
            free_cpu_millis: 1000,
            free_memory_bytes: gib << 30,
            runtime_classes: &[],
            public,
            public_address,
            taken: taken.iter().map(|p| Taken { port: p.clone(), by: "web/x".into() }).collect(),
        };
        let http = [port(80, 0, tcp)];
        let private = node("private", 64, false, true, &[]);
        let natted = node("natted", 64, true, false, &[]);
        let busy = || node("busy", 32, true, true, &[port(70, 90, tcp)]);
        let free = || node("free", 1, true, true, &[port(80, 0, udp), port(81, 0, tcp)]);
        for (nodes, gib, want) in [
            (vec![private.clone(), natted.clone(), busy(), free()], 0, Ok("free")),
            (vec![private.clone()], 0, Err("need a node labeled atellar.io/public=true")),
            (vec![private.clone(), natted.clone()], 0, Err("behind NAT")),
            (vec![natted, free()], 2, Err("no public node fits")),
            (vec![private, busy(), free()], 2, Err("public port 70-90/tcp is taken by web/x on busy")),
        ] {
            let request = Request {
                cpu_millis: 0,
                memory_bytes: gib << 30,
                node_selector: &any,
                runtime_class: RuntimeClass::Unspecified.into(),
                siblings: &alone,
                public_ports: &http,
            };
            match (pick(&nodes, &request), want) {
                (Ok(i), Ok(name)) => assert_eq!(nodes[i].name, name),
                (Err(e), Err(want)) => assert!(e.to_string().contains(want), "{e}"),
                (got, want) => panic!("{got:?}, want {want:?}"),
            }
        }
    }
}
