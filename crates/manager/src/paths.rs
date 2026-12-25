//! What path planning gets to know about the nodes (pure).

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, SystemTime};

use atellar_api::{domain_id, v1};
use atellar_topology::{Health, Input, Node, Reach};
use ipnet::IpNet;

use crate::grants;
use crate::view::View;

// Node labels with a meaning.
const RELAY_LABEL: &str = "atellar.io/relay";
const INGRESS_LABEL: &str = "atellar.io/ingress";

/// What the agents and the public probe found out about nodes.
#[derive(Clone, Default)]
pub struct Facts {
    /// By reporting node and peer.
    pub links: HashMap<(String, String), Link>,
    /// The address nodes were reached on from outside, `None` for those that did
    /// not answer.
    pub public: HashMap<String, Option<IpAddr>>,
}

/// A peer as one node sees it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Link {
    pub up: bool,
    pub rtt: Duration,
    /// The underlay address of the peer that answered probes.
    pub reachable: Option<IpAddr>,
    /// The WireGuard endpoint of the peer: its NAT mapping. Agents report it
    /// for direct paths only.
    pub endpoint: Option<SocketAddr>,
}

impl Facts {
    /// Records what `node` sees of its peers. Returns whether paths may change
    /// and the peers that are up.
    pub fn report(&mut self, node: &str, health: v1::PeerHealth) -> (bool, Vec<String>) {
        let (mut changed, mut up) = (false, Vec::new());
        for p in health.peers {
            let link = self.links.entry((node.to_owned(), p.node.clone())).or_default();
            let new = Link {
                up: p.up,
                rtt: Duration::from_micros(p.rtt_micros.max(0) as u64),
                reachable: p
                    .reachable
                    .iter()
                    .filter_map(|r| r.parse().ok())
                    .map(|r: SocketAddr| r.ip())
                    .next_back()
                    .or(link.reachable),
                endpoint: p.observed_endpoint.parse().ok(),
            };
            // A new round-trip time alone waits for the next plan.
            changed |= Link { rtt: link.rtt, ..new.clone() } != *link;
            *link = new;
            if p.up {
                up.push(p.node);
            }
        }
        (changed, up)
    }

    /// The public address of a node. Until it is probed, the one in its status
    /// counts, so that a restarted Manager keeps the paths.
    fn public(&self, node: &v1::Node) -> Option<IpAddr> {
        self.public.get(&node.meta.name).copied().unwrap_or_else(|| node.status.public_ip.parse().ok())
    }

    /// The NAT mappings of a node as its direct peers see them, in order; `None`
    /// until a peer reported about it.
    pub fn nat_endpoints(&self, node: &str) -> Option<Vec<String>> {
        let mut links = self.links.iter().filter(|((_, peer), _)| peer == node).map(|(_, l)| l).peekable();
        links.peek()?;
        let mut endpoints: Vec<_> = links.filter_map(|l| l.endpoint).map(|e| e.to_string()).collect();
        endpoints.sort_unstable();
        endpoints.dedup();
        Some(endpoints)
    }

    /// Forgets everything about a node.
    pub fn forget(&mut self, node: &str) {
        self.links.retain(|(from, to), _| from != node && to != node);
        self.public.remove(node);
    }
}

/// The input of one plan.
pub fn plan_input<'a>(view: &'a View<'a>, facts: &Facts, now: SystemTime) -> Input<'a> {
    let mut mapped: HashMap<&str, HashMap<SocketAddr, usize>> = HashMap::new();
    for ((_, peer), link) in &facts.links {
        if let Some(endpoint) = link.endpoint {
            *mapped.entry(peer).or_default().entry(endpoint).or_default() += 1;
        }
    }
    let node = |n: &v1::Node, public: Option<IpAddr>| {
        let status = &n.status;
        let observed_ip = status.observed_ip.parse().ok();
        // Shared private networks only; CGNAT space is the backbone's.
        let underlay = status.addresses.iter().filter_map(|a| a.parse::<IpNet>().ok());
        let underlay =
            underlay.filter(|p| private(p.addr()) && Some(p.addr()) != public && Some(p.addr()) != observed_ip);
        let seen = mapped.get(n.meta.name.as_str()).cloned().unwrap_or_default();
        Node {
            name: n.meta.name.clone(),
            cluster: n.cluster.clone(),
            backbone_ip: status.backbone_ip.parse().ok(),
            public_key: status.wireguard_public_key.clone(),
            underlay: underlay.collect(),
            public,
            observed_ip,
            mapped: merge_nat_endpoints(seen, &status.nat_endpoints),
            relay: labeled(n, RELAY_LABEL),
        }
    };
    let local = view.nodes.iter().map(|n| node(n, facts.public(n)));
    let remote = view.hub.nodes.values().filter(|n| n.cluster != view.cluster);
    let nodes = local.chain(remote.map(|n| node(n, n.status.public_ip.parse().ok()))).collect();

    let mut pairs = cross_pairs(view);
    for (i, a) in view.nodes.iter().enumerate() {
        pairs.extend(view.nodes[i + 1..].iter().map(|b| (a.meta.name.clone(), b.meta.name.clone())));
    }
    let reach = facts
        .links
        .iter()
        .filter_map(|((from, to), link)| Some(Reach { from: from.clone(), to: to.clone(), addr: link.reachable? }));
    let health = facts.links.iter().map(|(pair, link)| (pair.clone(), Health { up: link.up, rtt: link.rtt }));
    Input {
        cluster: view.cluster,
        nodes,
        reach: reach.collect(),
        pairs,
        paths: view.hub.paths.clone(),
        trusted: view.hub.segments.iter().filter(|s| s.trusted).map(|s| s.meta.name.clone()).collect(),
        health: health.collect(),
        now,
    }
}

/// The pairs with a node of another cluster that need a path: both host
/// containers of one routing domain, one hosts a container that an AccessGrant
/// lets connect to one on the other, or one is an ingress node and the other
/// hosts a backend of an Ingress.
fn cross_pairs(view: &View<'_>) -> Vec<(String, String)> {
    let mut domains: HashMap<&str, HashSet<u32>> = HashMap::new();
    let local = view.containers.iter().filter(|c| !c.spec.host_network);
    let local = local.map(|c| (c.status.node.as_str(), c.meta.namespace.as_str()));
    let remote = view.hub.endpoints.iter().map(|e| (e.node.as_str(), e.namespace.as_str()));
    for (node, namespace) in local.chain(remote).filter(|(node, _)| !node.is_empty()) {
        if let Some(ns) = view.hub.namespaces.get(namespace) {
            domains.entry(node).or_default().insert(domain_id(ns));
        }
    }
    let backends = view.ingress_backends();
    let backends: HashSet<&str> = backends.iter().map(|b| b.node).collect();
    let grants = grants::pairs(view);
    let ingress = |node: &str| view.hub.nodes.get(node).is_some_and(|n| labeled(n, INGRESS_LABEL));
    let needed = |a: &str, b: &str| {
        let share = || domains.get(a).zip(domains.get(b)).is_some_and(|(a, b)| !a.is_disjoint(b));
        let granted = || grants.contains(&(a, b)) || grants.contains(&(b, a));
        (ingress(a) && backends.contains(b)) || (ingress(b) && backends.contains(a)) || share() || granted()
    };
    let remote: Vec<_> = view.hub.nodes.values().filter(|n| n.cluster != view.cluster).collect();
    let mut pairs = Vec::new();
    for a in view.nodes.iter().map(|n| &n.meta.name) {
        let needed = remote.iter().map(|n| &n.meta.name).filter(|b| needed(a, b));
        pairs.extend(needed.map(|b| (a.clone(), b.clone())));
    }
    pairs
}

fn labeled(n: &v1::Node, label: &str) -> bool {
    n.meta.labels.get(label).is_some_and(|v| v == "true")
}

/// RFC 1918 and unique local addresses.
fn private(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(a) => a.is_private(),
        IpAddr::V6(a) => a.is_unique_local(),
    }
}

/// Merges a node's NAT mappings seen here, with how many peers see each, with
/// those in its status. The one most peers see comes first: a NAT that ran out
/// of its port for one destination maps others elsewhere.
fn merge_nat_endpoints(mut seen: HashMap<SocketAddr, usize>, status: &[String]) -> Vec<SocketAddr> {
    for endpoint in status.iter().filter_map(|e| e.parse().ok()) {
        *seen.entry(endpoint).or_default() += 1;
    }
    let mut endpoints: Vec<_> = seen.into_iter().collect();
    endpoints.sort_unstable_by_key(|(endpoint, count)| (Reverse(*count), *endpoint));
    endpoints.into_iter().map(|(endpoint, _)| endpoint).collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use atellar_api::resource;

    use super::*;
    use crate::view::Hub;

    #[test]
    fn nat_endpoints() {
        let (a, b) = ("10.0.0.1:51820", "10.0.0.1:45500");
        for (name, seen, status, want) in [
            ("none", &[][..], &[][..], &[][..]),
            ("status only", &[], &[a, "bad"], &[a]),
            ("most observers first", &[b, a], &[a], &[a, b]),
            ("ties by address", &[a, b], &[], &[b, a]),
        ] {
            let seen = seen.iter().map(|e| (e.parse().unwrap(), 1)).collect();
            let status: Vec<_> = status.iter().map(|s| s.to_string()).collect();
            let got: Vec<_> = merge_nat_endpoints(seen, &status).iter().map(|e| e.to_string()).collect();
            assert_eq!(got, want, "{name}");
        }
    }

    #[test]
    fn peer_reports() {
        let mut facts = Facts::default();
        let peer = |up, rtt_micros, endpoint: &str, reachable: &[&str]| v1::PeerState {
            node: "b".into(),
            up,
            rtt_micros,
            observed_endpoint: endpoint.into(),
            reachable: reachable.iter().map(|r| r.to_string()).collect(),
            ..Default::default()
        };
        for (name, state, changed, endpoints) in [
            ("first", peer(true, 10, "", &[]), true, &[][..]),
            ("only the round trip", peer(true, 20, "", &[]), false, &[]),
            ("reachable", peer(true, 20, "", &["10.0.1.2:7474"]), true, &[]),
            ("stays reachable", peer(true, 20, "", &[]), false, &[]),
            ("mapping", peer(true, 20, "203.0.113.1:4000", &[]), true, &["203.0.113.1:4000"]),
            ("mapping gone", peer(true, 20, "", &[]), true, &[]),
            ("down", peer(false, 0, "", &[]), true, &[]),
        ] {
            let up = state.up;
            let got = facts.report("a", v1::PeerHealth { peers: vec![state], ..Default::default() });
            assert_eq!(got, (changed, if up { vec!["b".to_owned()] } else { vec![] }), "{name}");
            assert_eq!(facts.nat_endpoints("b").unwrap(), endpoints, "{name}");
        }
        facts.forget("b");
        assert!(facts.links.is_empty() && facts.nat_endpoints("b").is_none());
    }

    #[test]
    fn input_of_a_plan() {
        let node = |name: &str, cluster: &str, label: &str, addresses: &[&str]| v1::Node {
            meta: v1::Meta {
                name: name.into(),
                labels: [(label.to_owned(), "true".to_owned())].into_iter().collect(),
                ..Default::default()
            }
            .into(),
            cluster: cluster.into(),
            status: v1::NodeStatus {
                addresses: addresses.iter().map(|a| a.to_string()).collect(),
                observed_ip: "192.168.7.7".into(),
                public_ip: if cluster == "eu" { "" } else { "203.0.113.9" }.into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };
        let meta = |namespace: &str, name: &str| {
            v1::Meta { namespace: namespace.into(), name: name.into(), ..Default::default() }.into()
        };
        let endpoint = |node: &str, namespace: &str| v1::Endpoint {
            node: node.into(),
            namespace: namespace.into(),
            ipv4: "10.1.0.9".into(),
            ready: true,
            ..Default::default()
        };
        let private = v1::NetworkType::Private;
        let segment = |name: &str, trusted| v1::Segment { meta: meta("", name), trusted, ..Default::default() };
        let port = v1::ServicePort { port: 80, target_port: 8080, ..Default::default() };
        let resources: Vec<_> = [
            resource(v1::Namespace {
                meta: meta("", "web"),
                network_type: v1::NetworkType::Default.into(),
                ..Default::default()
            }),
            resource(v1::Namespace {
                meta: meta("", "vault"),
                namespace_id: 9,
                network_type: private.into(),
                ..Default::default()
            }),
            resource(v1::Service { meta: meta("vault", "db"), ports: vec![port], ..Default::default() }),
            resource(v1::Ingress {
                meta: meta("vault", "site"),
                service: "db".into(),
                service_port: 80,
                ..Default::default()
            }),
            resource(segment("trusted", true)),
            resource(segment("other", false)),
            resource(node("edge", "eu", INGRESS_LABEL, &[])),
            resource(node("worker", "eu", "", &[])),
            resource(node("us-web", "us", "", &[])),
            resource(node("us-vault", "us", "", &[])),
            resource(node("us-idle", "us", "", &[])),
            resource(endpoint("us-web", "web")),
            resource(endpoint("us-vault", "vault")),
            resource(v1::AccessGrant {
                meta: meta("vault", "from-web"),
                from_namespace: "web".into(),
                services: vec![v1::GrantedService { service: "db".into(), ..Default::default() }],
                ..Default::default()
            }),
        ]
        .into_iter()
        .map(Arc::new)
        .collect();
        let hub = Hub::new(&resources);
        let local = ["10.0.1.5/24", "192.168.7.7/24", "100.64.0.1/32", "203.0.113.5/24", "fd12::1/64", "10.9.9.9/24"];
        let nodes = [node("edge", "eu", "", &[]), node("worker", "eu", RELAY_LABEL, &local)].map(Arc::new);
        let status = v1::ContainerStatus { node: "worker".into(), ipv4: "10.1.0.5".into(), ..Default::default() };
        let containers =
            [Arc::new(v1::Container { meta: meta("web", "x"), status: status.into(), ..Default::default() })];
        let view = View::new("eu", &hub, &nodes, &containers);
        assert_eq!(view.ingress_backends()[0].backend.port, 8080);

        let public = |a: &str| a.parse().ok();
        let facts = Facts { public: [("worker".to_owned(), public("10.9.9.9"))].into(), ..Default::default() };
        let input = plan_input(&view, &facts, SystemTime::now());
        let mut pairs = input.pairs.clone();
        pairs.sort_unstable();
        let want = [("edge", "us-vault"), ("edge", "worker"), ("worker", "us-vault"), ("worker", "us-web")];
        assert_eq!(pairs, want.map(|(a, b)| (a.to_owned(), b.to_owned())));
        assert_eq!(input.trusted, HashSet::from(["trusted".to_owned()]));
        let worker = input.nodes.iter().find(|n| n.name == "worker").unwrap();
        let underlay: Vec<_> = worker.underlay.iter().map(|p| p.to_string()).collect();
        assert_eq!((underlay, worker.relay), (vec!["10.0.1.5/24".to_owned(), "fd12::1/64".to_owned()], true));
        assert_eq!(worker.public, public("10.9.9.9"));
        let remote = input.nodes.iter().find(|n| n.name == "us-web").unwrap();
        assert_eq!(remote.public, public("203.0.113.9"));

        // Before the first probe the status counts, after it the probe.
        let known = v1::NodeStatus { public_ip: "203.0.113.5".into(), ..Default::default() };
        let known = v1::Node { status: known.into(), ..Default::default() };
        assert_eq!(Facts::default().public(&known), public("203.0.113.5"));
        let facts = Facts { public: [(String::new(), None)].into(), ..Default::default() };
        assert_eq!(facts.public(&known), None);
    }
}
