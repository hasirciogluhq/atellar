//! Decides how node pairs reach each other: underlay segments, the path type
//! per pair, relay assignment, and the WireGuard peers and relay sessions the
//! Manager pushes to agents.

mod segments;

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::ops::RangeInclusive;
use std::time::{Duration, SystemTime};

use atellar_api::v1::{self, PathType};
use atellar_api::{EnumValue, system_time, timestamp};
use ipnet::IpNet;

use segments::{label, overlaps, segments};

/// UDP port of every node's WireGuard device.
pub const WIREGUARD_PORT: u16 = 51820;
/// UDP port of every node's probe responder.
pub const PROBE_PORT: u16 = 7474;
/// Starts every probe: these bytes followed by 8 others, echoed unchanged.
pub const PROBE_MAGIC: [u8; 4] = *b"ATLP";

const RELAY_PORTS: RangeInclusive<i32> = 51900..=51999;

/// A hole punch that is not up for `PUNCH_TIMEOUT` failed; the pair then
/// relays for `PUNCH_BACKOFF`.
const PUNCH_TIMEOUT: Duration = Duration::from_secs(30);
const PUNCH_BACKOFF: Duration = Duration::from_secs(10 * 60);

/// How old the reported health of a path that stays up gets. A new one goes to
/// the Hub and comes back as a change of the input, so new ones with every plan
/// would never settle.
const REFRESH_HEALTH_AFTER: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Default)]
pub struct Node {
    pub name: String,
    pub cluster: String,
    pub backbone_ip: Option<IpAddr>,
    pub public_key: String,
    /// Private interface addresses with prefix length, outside the backbone pool.
    pub underlay: Vec<IpNet>,
    /// Public IP verified with a UDP probe; `None` behind NAT.
    pub public: Option<IpAddr>,
    /// Source IP the Manager saw the node connect from.
    pub observed_ip: Option<IpAddr>,
    /// NAT-mapped WireGuard endpoints peers observed for the node, preferred first.
    pub mapped: Vec<SocketAddr>,
    /// Labeled `atellar.io/relay=true`; relays only with a public IP.
    pub relay: bool,
}

/// `from`'s probe was answered on `to`'s underlay address `addr`.
#[derive(Clone, Debug)]
pub struct Reach {
    pub from: String,
    pub to: String,
    pub addr: IpAddr,
}

/// What a local node reports about one of its peers.
#[derive(Clone, Copy, Debug, Default)]
pub struct Health {
    pub up: bool,
    pub rtt: Duration,
}

#[derive(Clone, Debug)]
pub struct Input<'a> {
    /// Cluster of the calling Manager.
    pub cluster: &'a str,
    /// Every node named by `pairs` or by a relay of `paths`.
    pub nodes: Vec<Node>,
    pub reach: Vec<Reach>,
    /// Node pairs that need a path, in any order.
    pub pairs: Vec<(String, String)>,
    /// Existing paths from the Hub, with operator overrides.
    pub paths: Vec<&'a v1::Path>,
    /// Names of the segments the operator trusts.
    pub trusted: HashSet<String>,
    /// Keyed by local node and peer.
    pub health: HashMap<(String, String), Health>,
    pub now: SystemTime,
}

#[derive(Clone, Debug, Default)]
pub struct Output {
    pub segments: Vec<v1::Segment>,
    /// Paths of the pairs this cluster owns (`node_a` is local).
    pub paths: Vec<v1::Path>,
    /// WireGuard peers by local node.
    pub peers: HashMap<String, Vec<v1::Peer>>,
    /// Relay sessions by local relay node.
    pub relays: HashMap<String, Vec<v1::RelaySession>>,
}

/// Keeps the hole punching state between plans.
#[derive(Debug, Default)]
pub struct Planner {
    punches: HashMap<String, Punch>,
    /// The paths that relayed at the first plan and had no hole punch since. A
    /// restarted Manager keeps them for a backoff, as the last one did.
    relayed: Option<HashSet<String>>,
    /// The paths of the last plan, which the Hub may not have yet.
    planned: HashMap<String, v1::Path>,
}

#[derive(Clone, Copy, Debug)]
struct Punch {
    /// Start of the punch or last time it was up; start of the backoff when failed.
    since: SystemTime,
    failed: bool,
}

/// One planning pass: the input, indexed.
struct Plan<'a> {
    input: &'a Input<'a>,
    nodes: HashMap<&'a str, &'a Node>,
    reach: HashSet<(&'a str, &'a str, IpAddr)>,
    health: HashMap<(&'a str, &'a str), Health>,
    /// By member.
    segments: HashMap<&'a str, Vec<&'a v1::Segment>>,
    old: HashMap<&'a str, &'a v1::Path>,
}

impl Planner {
    /// Decides the paths of the owned pairs and derives peers and relay
    /// sessions. Hole punching times out only when this runs, so the Manager
    /// calls it periodically as well as on changes.
    pub fn plan(&mut self, input: &Input<'_>) -> Output {
        let segments = segments(input.cluster, &input.nodes, &input.reach);
        let plan = Plan::new(input, &segments);

        let mut pairs: Vec<(&Node, &Node)> = input
            .pairs
            .iter()
            .filter(|(a, b)| a != b)
            .filter_map(|(a, b)| Some((*plan.nodes.get(a.min(b).as_str())?, *plan.nodes.get(a.max(b).as_str())?)))
            .collect();
        pairs.sort_by_key(|(a, b)| (&a.name, &b.name));
        pairs.dedup_by_key(|(a, b)| (&a.name, &b.name));

        self.relayed.get_or_insert_with(|| {
            let relayed = input.paths.iter().filter(|p| p.r#type == PathType::WireguardRelay);
            relayed.map(|p| p.meta.name.clone()).collect()
        });
        let mut punches = HashMap::new();
        let mut paths = Vec::new();
        // Paths decided by the Manager of the other node's cluster.
        let mut followed = Vec::new();
        for (a, b) in pairs {
            let name = label(format!("{}--{}", a.name, b.name));
            let old = plan.old.get(name.as_str()).copied();
            if a.cluster != input.cluster {
                followed.extend(old);
                continue;
            }
            let mut path = v1::Path {
                node_a: a.name.clone(),
                node_b: b.name.clone(),
                r#override: old.map(|old| old.r#override.clone()).unwrap_or_default(),
                ..Default::default()
            };
            path.r#type = plan.choose(&path, || self.punching(&name, &plan, a, b, &mut punches)).into();
            path.meta = v1::Meta { name, ..Default::default() }.into();
            paths.push(path);
        }
        self.punches = punches;
        plan.assign_relays(&mut paths);

        let mut relays: HashMap<String, Vec<v1::RelaySession>> = HashMap::new();
        for path in &mut paths {
            let health = plan.health.get(&(path.node_a.as_str(), path.node_b.as_str())).copied().unwrap_or_default();
            let old = self.planned.get(&path.meta.name).or(plan.old.get(path.meta.name.as_str()).copied());
            path.up = path.r#type != PathType::Unspecified && health.up;
            let fresh = |old: &&v1::Path| {
                let age = input.now.duration_since(system_time(&old.last_ok));
                old.up && age.is_ok_and(|age| age < REFRESH_HEALTH_AFTER)
            };
            if let Some(old) = old.filter(fresh).filter(|_| path.up) {
                path.rtt_micros = old.rtt_micros;
                path.last_ok = old.last_ok.clone();
            } else if path.up {
                path.rtt_micros = health.rtt.as_micros() as i64;
                path.last_ok = timestamp(input.now).into();
            } else if let Some(old) = old {
                path.last_ok = old.last_ok.clone();
            }
            if path.r#type == PathType::WireguardRelay {
                relays.entry(path.relay.clone()).or_default().push(v1::RelaySession {
                    port: path.relay_port as u32,
                    a_ip: source_ip(plan.nodes[path.node_a.as_str()]),
                    b_ip: source_ip(plan.nodes[path.node_b.as_str()]),
                    ..Default::default()
                });
            }
        }

        let mut peers: HashMap<String, Vec<v1::Peer>> = HashMap::new();
        for path in paths.iter().chain(followed) {
            for (local, peer) in [(&path.node_a, &path.node_b), (&path.node_b, &path.node_a)] {
                let (Some(local), Some(peer)) = (plan.nodes.get(local.as_str()), plan.nodes.get(peer.as_str())) else {
                    continue;
                };
                if local.cluster == input.cluster {
                    peers.entry(local.name.clone()).or_default().extend(plan.peer(local, peer, path));
                }
            }
        }

        paths.sort_by(|x, y| x.meta.name.cmp(&y.meta.name));
        for peers in peers.values_mut() {
            peers.sort_by(|x, y| x.node.cmp(&y.node));
        }
        for sessions in relays.values_mut() {
            sessions.sort_by_key(|s| s.port);
        }
        self.planned = paths.iter().map(|p| (p.meta.name.clone(), p.clone())).collect();
        Output { segments, paths, peers, relays }
    }

    /// Advances the hole punching state of a pair behind NAT on both sides and
    /// tells whether to keep punching instead of relaying.
    fn punching(&mut self, path: &str, plan: &Plan<'_>, a: &Node, b: &Node, next: &mut HashMap<String, Punch>) -> bool {
        let now = plan.input.now;
        let up = plan.health.get(&(a.name.as_str(), b.name.as_str())).is_some_and(|h| h.up);
        let punch = match self.punches.get(path).copied() {
            None => Punch { since: now, failed: self.relayed.as_mut().is_some_and(|r| r.remove(path)) },
            Some(p) => {
                let elapsed = now.duration_since(p.since).unwrap_or_default();
                match p.failed {
                    true if elapsed >= PUNCH_BACKOFF => Punch { since: now, failed: false },
                    true => p,
                    false if up => Punch { since: now, failed: false },
                    false if elapsed >= PUNCH_TIMEOUT => Punch { since: now, failed: true },
                    false => p,
                }
            }
        };
        next.insert(path.to_owned(), punch);
        !punch.failed
    }
}

impl<'a> Plan<'a> {
    fn new(input: &'a Input<'a>, segments: &'a [v1::Segment]) -> Self {
        let mut by_member: HashMap<&str, Vec<&v1::Segment>> = HashMap::new();
        for s in segments {
            for n in &s.nodes {
                by_member.entry(n).or_default().push(s);
            }
        }
        Self {
            input,
            nodes: input.nodes.iter().map(|n| (n.name.as_str(), n)).collect(),
            reach: input.reach.iter().map(|r| (r.from.as_str(), r.to.as_str(), r.addr)).collect(),
            health: input.health.iter().map(|((a, b), h)| ((a.as_str(), b.as_str()), *h)).collect(),
            segments: by_member,
            old: input.paths.iter().map(|p| (p.meta.name.as_str(), *p)).collect(),
        }
    }

    /// The path type of an owned pair. A pin applies only when it is feasible
    /// with the known facts; otherwise the normal order decides. A relayed path
    /// may still become unspecified in [`Self::assign_relays`] when no relay
    /// port is free.
    fn choose(&self, path: &v1::Path, punching: impl FnOnce() -> bool) -> PathType {
        if path.r#override.disabled {
            return PathType::Unspecified;
        }
        let (a, b) = (self.nodes[path.node_a.as_str()], self.nodes[path.node_b.as_str()]);
        let segment = self.shared(&a.name, &b.name);
        // Trusted underlay never crosses clusters: both sides must agree on the
        // arrival device and only the owner decides.
        let same_cluster = b.cluster == self.input.cluster;
        let public = a.public.is_some() || b.public.is_some();
        // Punching needs both NAT mappings: each side sends to the other's.
        let mapped = !a.mapped.is_empty() && !b.mapped.is_empty();
        let relay = self.input.nodes.iter().any(|n| self.eligible(&n.name, path));

        if let Some(pin) = path.r#override.pin.as_known()
            && match pin {
                PathType::Underlay => segment.is_some() && same_cluster,
                PathType::WireguardUnderlay => segment.is_some(),
                PathType::WireguardDirect => public || mapped,
                PathType::WireguardRelay => relay,
                PathType::Unspecified => false,
            }
        {
            return pin;
        }
        match segment {
            Some(s) if same_cluster && self.input.trusted.contains(&s.meta.name) => PathType::Underlay,
            Some(_) => PathType::WireguardUnderlay,
            None if public => PathType::WireguardDirect,
            // Without a relay, punching is the only chance, so it never gives up.
            None if mapped && (!relay || punching()) => PathType::WireguardDirect,
            None => PathType::WireguardRelay,
        }
    }

    /// A segment containing both nodes, a trusted one first.
    fn shared(&self, a: &str, b: &str) -> Option<&'a v1::Segment> {
        let shared = self.segments.get(a)?.iter().copied().filter(|s| s.nodes.iter().any(|n| n == b));
        shared.min_by_key(|s| !self.input.trusted.contains(&s.meta.name))
    }

    /// Whether node `name` may relay the path. Only local relays are used, so
    /// this Manager is the only one assigning their ports.
    fn eligible(&self, name: &str, path: &v1::Path) -> bool {
        self.nodes.get(name).is_some_and(|r| r.cluster == self.input.cluster && r.relay && r.public.is_some())
            && name != path.node_a
            && name != path.node_b
            && !path.r#override.forbid_relays.iter().any(|f| f == name)
    }

    /// Sets relay and port of the relayed paths. A path keeps the override
    /// relay, or else its current relay, while eligible, and keeps its port when
    /// still free; new assignments go to the relay with the fewest sessions,
    /// then the lowest RTT to the pair, then the name.
    fn assign_relays(&self, paths: &mut [v1::Path]) {
        let mut load: HashMap<String, usize> = HashMap::new();
        let mut taken: HashMap<String, HashSet<i32>> = HashMap::new();
        let mut pending = Vec::new();
        for path in paths.iter_mut().filter(|p| p.r#type == PathType::WireguardRelay) {
            let old = self.old.get(path.meta.name.as_str());
            let (old_relay, old_port) = old.map_or(("", 0), |old| (old.relay.as_str(), old.relay_port));
            let relay = [path.r#override.relay.as_str(), old_relay].into_iter().find(|r| self.eligible(r, path));
            if let Some(relay) = relay.map(str::to_owned) {
                *load.entry(relay.clone()).or_default() += 1;
                path.relay = relay;
                if path.relay == old_relay
                    && RELAY_PORTS.contains(&old_port)
                    && taken.entry(path.relay.clone()).or_default().insert(old_port)
                {
                    path.relay_port = old_port;
                    continue;
                }
            }
            pending.push(path);
        }

        for path in pending {
            let free_port = |relay: &str| {
                let taken = taken.get(relay);
                RELAY_PORTS.into_iter().find(|p| taken.is_none_or(|t| !t.contains(p)))
            };
            if path.relay.is_empty() {
                let relays = self.input.nodes.iter().map(|n| n.name.as_str());
                let best = relays.filter(|r| self.eligible(r, path) && free_port(r).is_some()).min_by_key(|r| {
                    let rtt = self.rtt(&path.node_a, r) + self.rtt(&path.node_b, r);
                    (load.get(*r).copied().unwrap_or(0), rtt, *r)
                });
                if let Some(best) = best {
                    *load.entry(best.to_owned()).or_default() += 1;
                    path.relay = best.to_owned();
                }
            }
            match free_port(&path.relay) {
                Some(port) if !path.relay.is_empty() => {
                    taken.entry(path.relay.clone()).or_default().insert(port);
                    path.relay_port = port;
                }
                // No relay with a free port: the pair is unreachable until one appears.
                _ => {
                    path.r#type = PathType::Unspecified.into();
                    path.relay.clear();
                }
            }
        }
    }

    /// The reported RTT between two nodes; an unknown or down link counts as
    /// one hour.
    fn rtt(&self, a: &str, b: &str) -> Duration {
        let reported = [(a, b), (b, a)].into_iter().filter_map(|k| self.health.get(&k)).find(|h| h.up);
        reported.map_or(Duration::from_secs(60 * 60), |h| h.rtt)
    }

    /// `local`'s WireGuard peer for the counterpart of `path`, or `None` when it
    /// has no endpoint to use.
    fn peer(&self, local: &Node, peer: &Node, path: &v1::Path) -> Option<v1::Peer> {
        let endpoint = |ip: IpAddr, port| SocketAddr::new(ip, port).to_string();
        let path_type = path.r#type.as_known()?;
        // An empty WireGuard endpoint is fine: WireGuard learns it from the
        // peer's first handshake.
        let endpoint = match path_type {
            PathType::Unspecified => return None,
            PathType::Underlay => self.underlay_ip(local, peer)?.to_string(),
            PathType::WireguardUnderlay => {
                self.underlay_ip(local, peer).map_or_else(String::new, |ip| endpoint(ip, WIREGUARD_PORT))
            }
            PathType::WireguardDirect => match peer.public {
                Some(ip) => endpoint(ip, WIREGUARD_PORT),
                None => peer.mapped.first().map_or_else(String::new, SocketAddr::to_string),
            },
            PathType::WireguardRelay => {
                endpoint(self.nodes.get(path.relay.as_str())?.public?, u16::try_from(path.relay_port).ok()?)
            }
        };
        let probes = peer.underlay.iter().map(|p| SocketAddr::new(p.addr(), PROBE_PORT));
        let mut candidates: Vec<_> = probes.chain(peer.mapped.iter().copied()).map(|c| c.to_string()).collect();
        candidates.sort();
        candidates.dedup();
        Some(v1::Peer {
            node: peer.name.clone(),
            cluster: peer.cluster.clone(),
            backbone_ip: ip_string(peer.backbone_ip),
            public_key: peer.public_key.clone(),
            path_type: EnumValue::from(path_type),
            endpoint,
            candidates,
            keepalive: path_type != PathType::Underlay
                && (local.public.is_none() || path_type == PathType::WireguardRelay),
            ..Default::default()
        })
    }

    /// `peer`'s address on the underlay it shares with `local`: inside their
    /// shared segment, or overlapping one of `local`'s prefixes when this
    /// Manager saw no probe between them (a cross-cluster path decided
    /// elsewhere). A probe-confirmed address wins.
    fn underlay_ip(&self, local: &Node, peer: &Node) -> Option<IpAddr> {
        let segment = self.shared(&local.name, &peer.name).and_then(|s| s.cidr.parse::<IpNet>().ok());
        let on_shared = |p: &&IpNet| match segment {
            Some(cidr) => cidr.contains(&p.addr()),
            None => local.underlay.iter().any(|l| overlaps(l, p)),
        };
        let shared = peer.underlay.iter().filter(on_shared).map(IpNet::addr);
        shared.min_by_key(|addr| !self.reach.contains(&(local.name.as_str(), peer.name.as_str(), *addr)))
    }
}

/// The address a relay sees the node's packets come from.
fn source_ip(n: &Node) -> String {
    ip_string(n.public.or(n.observed_ip))
}

fn ip_string(ip: Option<IpAddr>) -> String {
    ip.map_or_else(String::new, |ip| ip.to_string())
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use atellar_api::v1::PathOverride;
    use atellar_api::{MessageField, enum_name};

    use super::*;

    const SEG_A: &str = "c1-10-0-1-0-24";
    const T0: SystemTime = UNIX_EPOCH;

    fn ip(s: &str) -> Option<IpAddr> {
        Some(s.parse().unwrap())
    }

    pub(crate) fn reach(from: &str, to: &str, addr: &str) -> Reach {
        Reach { from: from.to_owned(), to: to.to_owned(), addr: addr.parse().unwrap() }
    }

    /// The e2e topology: seg-a 10.0.1.0/24 and seg-b 10.0.2.0/24 span clusters,
    /// c3-w2 has no underlay, and c1-w2 and c2-w2 are behind NAT in different
    /// segments.
    pub(crate) fn aws_nodes() -> Vec<Node> {
        let node = |name: &str, backbone, underlay: &[&str], relay| Node {
            name: name.to_owned(),
            cluster: name[..2].to_owned(),
            backbone_ip: ip(backbone),
            public_key: format!("key-{name}"),
            underlay: underlay.iter().map(|u| u.parse().unwrap()).collect(),
            relay,
            ..Default::default()
        };
        let public = |addr, n| Node { public: ip(addr), observed_ip: ip(addr), ..n };
        let nat = |addr, port, n| {
            let observed_ip = ip(addr);
            Node { observed_ip, mapped: vec![SocketAddr::new(observed_ip.unwrap(), port)], ..n }
        };
        vec![
            public("203.0.113.11", node("c1-w1", "100.64.0.1", &["10.0.1.11/24"], true)),
            nat("198.51.100.12", 40012, node("c1-w2", "100.64.0.2", &["10.0.2.12/24"], false)),
            public("203.0.113.21", node("c2-w1", "100.64.0.3", &["10.0.2.21/24"], true)),
            nat("198.51.100.22", 40022, node("c2-w2", "100.64.0.4", &["10.0.1.22/24"], false)),
            public("203.0.113.31", node("c3-w1", "100.64.0.5", &["10.0.1.31/24"], true)),
            public("203.0.113.32", node("c3-w2", "100.64.0.6", &[], false)),
        ]
    }

    pub(crate) fn aws_reach() -> Vec<Reach> {
        vec![
            reach("c1-w1", "c2-w2", "10.0.1.22"),
            reach("c3-w1", "c1-w1", "10.0.1.11"),
            reach("c1-w2", "c2-w1", "10.0.2.21"),
        ]
    }

    /// A test case's input and the existing paths it borrows on use.
    struct Case {
        input: Input<'static>,
        paths: Vec<v1::Path>,
    }

    impl Case {
        /// Cluster c1's view: every pair with a c1 node.
        fn aws() -> Self {
            let nodes = aws_nodes();
            let mut pairs = Vec::new();
            for a in ["c1-w1", "c1-w2"] {
                for n in nodes.iter().filter(|n| n.name != a && !(a == "c1-w2" && n.name == "c1-w1")) {
                    pairs.push((n.name.clone(), a.to_owned()));
                }
            }
            let input = Input {
                cluster: "c1",
                nodes,
                reach: aws_reach(),
                pairs,
                paths: vec![],
                trusted: HashSet::new(),
                health: HashMap::new(),
                now: T0,
            };
            Self { input, paths: vec![] }
        }

        fn plan(&self) -> Output {
            self.plan_with(&mut Planner::default())
        }

        fn plan_with(&self, planner: &mut Planner) -> Output {
            planner.plan(&Input { paths: self.paths.iter().collect(), ..self.input.clone() })
        }

        /// The named node, added to cluster c1 when missing.
        fn node(&mut self, name: &str) -> &mut Node {
            let nodes = &mut self.input.nodes;
            let i = nodes.iter().position(|n| n.name == name).unwrap_or_else(|| {
                nodes.push(Node {
                    name: name.to_owned(),
                    cluster: "c1".to_owned(),
                    backbone_ip: ip("100.64.1.1"),
                    public_key: format!("key-{name}"),
                    ..Default::default()
                });
                nodes.len() - 1
            });
            &mut nodes[i]
        }

        fn pair(&mut self, a: &str, b: &str) {
            self.input.pairs.push((a.to_owned(), b.to_owned()));
        }

        /// A second public relay of c1 without underlay.
        fn add_relay(&mut self) {
            let relay = self.node("c1-r2");
            (relay.relay, relay.public) = (true, ip("203.0.113.12"));
        }

        /// c1-w3, NAT'd on seg-a, confirmed by a probe to c1-w1.
        fn add_local(&mut self) {
            self.node("c1-w3").underlay = vec!["10.0.1.13/24".parse().unwrap()];
            self.input.reach.push(reach("c1-w3", "c1-w1", "10.0.1.11"));
            self.pair("c1-w1", "c1-w3");
        }

        /// c1-n3, behind NAT without a mapping, paired with both NAT'd nodes.
        fn add_unmapped(&mut self) {
            self.node("c1-n3");
            self.pair("c1-w2", "c1-n3");
            self.pair("c2-w2", "c1-n3");
        }

        fn no_mapped(&mut self) {
            self.node("c1-w2").mapped.clear();
            self.node("c2-w2").mapped.clear();
        }

        fn trust(&mut self, segment: &str) {
            self.input.trusted.insert(segment.to_owned());
        }

        fn health(&mut self, a: &str, b: &str, up: bool, rtt_millis: u64) {
            let health = Health { up, rtt: Duration::from_millis(rtt_millis) };
            self.input.health.insert((a.to_owned(), b.to_owned()), health);
        }

        fn override_path(&mut self, name: &str, r#override: PathOverride) {
            self.paths.push(v1::Path { r#override: r#override.into(), ..path(name) });
        }
    }

    fn path(name: &str) -> v1::Path {
        v1::Path { meta: v1::Meta { name: name.to_owned(), ..Default::default() }.into(), ..Default::default() }
    }

    fn relay_path(name: &str, relay: &str, relay_port: i32) -> v1::Path {
        v1::Path { r#type: PathType::WireguardRelay.into(), relay: relay.to_owned(), relay_port, ..path(name) }
    }

    fn pin(pin: PathType) -> PathOverride {
        PathOverride { pin: pin.into(), ..Default::default() }
    }

    fn disabled() -> PathOverride {
        PathOverride { disabled: true, ..Default::default() }
    }

    fn forbid(relay: &str) -> PathOverride {
        PathOverride { forbid_relays: vec![relay.to_owned()], ..Default::default() }
    }

    fn via(relay: &str) -> PathOverride {
        PathOverride { relay: relay.to_owned(), ..Default::default() }
    }

    fn summary(p: &v1::Path) -> String {
        let name = enum_name(p.r#type);
        if p.relay.is_empty() { name } else { format!("{name} {}:{}", p.relay, p.relay_port) }
    }

    #[test]
    fn paths() {
        type Mod = fn(&mut Case);
        // A subset of the owned paths.
        type Want = &'static [(&'static str, &'static str)];
        let cases: &[(&str, Mod, Want)] = &[
            (
                "aws topology",
                |_| {},
                &[
                    ("c1-w1--c1-w2", "wireguard_direct"),
                    ("c1-w1--c2-w1", "wireguard_direct"),
                    ("c1-w1--c2-w2", "wireguard_underlay"),
                    ("c1-w1--c3-w1", "wireguard_underlay"),
                    ("c1-w1--c3-w2", "wireguard_direct"),
                    ("c1-w2--c2-w1", "wireguard_underlay"),
                    ("c1-w2--c2-w2", "wireguard_direct"), // hole punching
                    ("c1-w2--c3-w1", "wireguard_direct"),
                    ("c1-w2--c3-w2", "wireguard_direct"),
                ],
            ),
            (
                "trusted segment: underlay inside the cluster, wireguard across clusters",
                |c| {
                    c.add_local();
                    c.trust(SEG_A);
                },
                &[("c1-w1--c1-w3", "underlay"), ("c1-w1--c2-w2", "wireguard_underlay")],
            ),
            ("untrusted segment inside the cluster", Case::add_local, &[("c1-w1--c1-w3", "wireguard_underlay")]),
            (
                "a trusted segment is preferred",
                |c| {
                    c.add_local();
                    for (name, addr) in [("c1-w1", "10.0.0.11/24"), ("c1-w3", "10.0.0.13/24")] {
                        c.node(name).underlay.push(addr.parse().unwrap());
                    }
                    c.input.reach.push(reach("c1-w3", "c1-w1", "10.0.0.11"));
                    c.trust(SEG_A);
                },
                &[("c1-w1--c1-w3", "underlay")],
            ),
            (
                "disabled",
                |c| c.override_path("c1-w1--c1-w2", PathOverride { disabled: true, ..pin(PathType::WireguardDirect) }),
                &[("c1-w1--c1-w2", "unspecified")],
            ),
            (
                "pins",
                |c| {
                    c.add_local();
                    c.override_path("c1-w1--c1-w3", pin(PathType::Underlay));
                    c.override_path("c1-w2--c3-w2", pin(PathType::WireguardRelay));
                    c.override_path("c1-w2--c2-w1", pin(PathType::WireguardDirect));
                },
                &[
                    ("c1-w1--c1-w3", "underlay"),
                    ("c1-w2--c3-w2", "wireguard_relay c1-w1:51900"),
                    ("c1-w2--c2-w1", "wireguard_direct"),
                ],
            ),
            (
                "infeasible pins fall through",
                |c| {
                    c.override_path("c1-w1--c2-w2", pin(PathType::Underlay)); // cross-cluster
                    c.override_path("c1-w1--c1-w2", pin(PathType::WireguardRelay)); // c1-w1 is the only relay
                    c.override_path("c1-w1--c3-w2", pin(PathType::WireguardUnderlay));
                },
                &[
                    ("c1-w1--c2-w2", "wireguard_underlay"),
                    ("c1-w1--c1-w2", "wireguard_direct"),
                    ("c1-w1--c3-w2", "wireguard_direct"),
                ],
            ),
            (
                "both behind NAT without mapping relay",
                Case::no_mapped,
                &[("c1-w2--c2-w2", "wireguard_relay c1-w1:51900")],
            ),
            (
                "one side's mapping alone cannot punch",
                |c| c.node("c2-w2").mapped.clear(),
                &[("c1-w2--c2-w2", "wireguard_relay c1-w1:51900")],
            ),
            (
                "no relay: unreachable",
                |c| {
                    c.no_mapped();
                    c.node("c1-w1").relay = false;
                },
                &[("c1-w2--c2-w2", "unspecified")],
            ),
            (
                "no relay: punching never gives up",
                |c| c.node("c1-w1").relay = false,
                &[("c1-w2--c2-w2", "wireguard_direct")],
            ),
            (
                "relays of other clusters are never used",
                |c| {
                    c.no_mapped();
                    c.override_path("c1-w2--c2-w2", via("c2-w1"));
                },
                &[("c1-w2--c2-w2", "wireguard_relay c1-w1:51900")],
            ),
            (
                "forced relay",
                |c| {
                    c.no_mapped();
                    c.add_relay();
                    c.override_path("c1-w2--c2-w2", via("c1-w1"));
                },
                &[("c1-w2--c2-w2", "wireguard_relay c1-w1:51900")],
            ),
            (
                "forbidden relay",
                |c| {
                    c.no_mapped();
                    c.add_relay();
                    c.override_path("c1-w2--c2-w2", forbid("c1-r2"));
                },
                &[("c1-w2--c2-w2", "wireguard_relay c1-w1:51900")],
            ),
            (
                "only relay forbidden: unreachable",
                |c| {
                    c.no_mapped();
                    c.override_path("c1-w2--c2-w2", forbid("c1-w1"));
                },
                &[("c1-w2--c2-w2", "unspecified")],
            ),
            (
                "relay with the lowest rtt",
                |c| {
                    c.no_mapped();
                    c.add_relay();
                    c.health("c1-w2", "c1-w1", true, 5);
                    c.health("c1-r2", "c1-w2", true, 20);
                },
                &[("c1-w2--c2-w2", "wireguard_relay c1-w1:51900")],
            ),
            (
                "relay sessions spread, then name",
                |c| {
                    c.no_mapped();
                    c.add_relay();
                    c.add_unmapped();
                },
                &[
                    ("c1-n3--c1-w2", "wireguard_relay c1-r2:51900"),
                    ("c1-n3--c2-w2", "wireguard_relay c1-w1:51900"),
                    ("c1-w2--c2-w2", "wireguard_relay c1-r2:51901"),
                ],
            ),
            (
                "relay and port kept, new pairs get the smallest free port",
                |c| {
                    c.no_mapped();
                    c.add_relay();
                    c.add_unmapped();
                    c.paths.push(relay_path("c1-w2--c2-w2", "c1-w1", 51905));
                    c.paths.push(relay_path("c1-n3--c2-w2", "c1-w1", 51900));
                },
                &[
                    ("c1-n3--c1-w2", "wireguard_relay c1-r2:51900"),
                    ("c1-n3--c2-w2", "wireguard_relay c1-w1:51900"),
                    ("c1-w2--c2-w2", "wireguard_relay c1-w1:51905"),
                ],
            ),
            (
                "a changed relay and a duplicate port get new ports",
                |c| {
                    c.no_mapped();
                    c.add_relay();
                    c.add_unmapped();
                    c.paths.push(v1::Path {
                        r#override: via("c1-r2").into(),
                        ..relay_path("c1-n3--c1-w2", "c1-w1", 51901)
                    });
                    c.paths.push(relay_path("c1-n3--c2-w2", "c1-w1", 51900));
                    c.paths.push(relay_path("c1-w2--c2-w2", "c1-w1", 51900));
                },
                &[
                    ("c1-n3--c1-w2", "wireguard_relay c1-r2:51900"),
                    ("c1-n3--c2-w2", "wireguard_relay c1-w1:51900"),
                    ("c1-w2--c2-w2", "wireguard_relay c1-w1:51901"),
                ],
            ),
        ];
        for (name, modify, want) in cases {
            let mut case = Case::aws();
            modify(&mut case);
            let out = case.plan();
            let got: HashMap<_, _> = out.paths.iter().map(|p| (p.meta.name.as_str(), summary(p))).collect();
            for (path, want) in *want {
                assert_eq!(got.get(path).map(String::as_str), Some(*want), "{name}: {path}");
            }
        }
    }

    #[test]
    fn relay_ports_run_out() {
        let mut case = Case::aws();
        for i in 0..=RELAY_PORTS.count() {
            let name = format!("c1-x{i:03}");
            case.node(&name);
            case.pair("c2-w2", &name);
        }
        let out = case.plan();
        let relayed = out.paths.iter().filter(|p| p.r#type == PathType::WireguardRelay).count();
        assert_eq!((relayed, out.relays["c1-w1"].len()), (100, 100));
        let last = out.paths.iter().find(|p| p.meta.name == "c1-x100--c2-w2").unwrap();
        assert_eq!(summary(last), "unspecified");
    }

    #[test]
    fn peers() {
        type Mod = fn(&mut Case);
        type Want = Option<(PathType, &'static str, bool, &'static [&'static str])>;
        // Type, endpoint, keepalive and candidates of the peer.
        let cases: &[(&str, Mod, &str, &str, Want)] = &[
            (
                "direct to a public peer from behind NAT",
                |_| {},
                "c1-w2",
                "c1-w1",
                Some((PathType::WireguardDirect, "203.0.113.11:51820", true, &["10.0.1.11:7474"])),
            ),
            (
                "direct to a NAT'd peer uses its mapping",
                |_| {},
                "c1-w1",
                "c1-w2",
                Some((
                    PathType::WireguardDirect,
                    "198.51.100.12:40012",
                    false,
                    &["10.0.2.12:7474", "198.51.100.12:40012"],
                )),
            ),
            (
                "hole punching",
                |_| {},
                "c1-w2",
                "c2-w2",
                Some((
                    PathType::WireguardDirect,
                    "198.51.100.22:40022",
                    true,
                    &["10.0.1.22:7474", "198.51.100.22:40022"],
                )),
            ),
            (
                "wireguard underlay",
                |_| {},
                "c1-w1",
                "c2-w2",
                Some((
                    PathType::WireguardUnderlay,
                    "10.0.1.22:51820",
                    false,
                    &["10.0.1.22:7474", "198.51.100.22:40022"],
                )),
            ),
            (
                "wireguard underlay from behind NAT",
                |_| {},
                "c1-w2",
                "c2-w1",
                Some((PathType::WireguardUnderlay, "10.0.2.21:51820", true, &["10.0.2.21:7474"])),
            ),
            (
                "trusted underlay",
                |c| {
                    c.add_local();
                    c.trust(SEG_A);
                },
                "c1-w3",
                "c1-w1",
                Some((PathType::Underlay, "10.0.1.11", false, &["10.0.1.11:7474"])),
            ),
            (
                "the probed address of a peer with two addresses",
                |c| {
                    c.add_local();
                    c.node("c1-w1").underlay.insert(0, "10.0.1.10/24".parse().unwrap());
                },
                "c1-w3",
                "c1-w1",
                Some((PathType::WireguardUnderlay, "10.0.1.11:51820", true, &["10.0.1.10:7474", "10.0.1.11:7474"])),
            ),
            (
                "relay",
                Case::no_mapped,
                "c1-w2",
                "c2-w2",
                Some((PathType::WireguardRelay, "203.0.113.11:51900", true, &["10.0.1.22:7474"])),
            ),
            (
                "relay from a public node keeps alive",
                |c| {
                    c.add_relay();
                    c.override_path("c1-w1--c3-w2", pin(PathType::WireguardRelay));
                },
                "c1-w1",
                "c3-w2",
                Some((PathType::WireguardRelay, "203.0.113.12:51900", true, &[])),
            ),
            ("disabled", |c| c.override_path("c1-w1--c1-w2", disabled()), "c1-w1", "c1-w2", None),
            (
                "unreachable",
                |c| {
                    c.no_mapped();
                    c.node("c1-w1").relay = false;
                },
                "c1-w2",
                "c2-w2",
                None,
            ),
        ];
        for (name, modify, local, peer, want) in cases {
            let mut case = Case::aws();
            modify(&mut case);
            let out = case.plan();
            let got = out.peers[*local].iter().find(|p| p.node == *peer);
            let node = case.node(peer);
            let want = want.map(|(path_type, endpoint, keepalive, candidates)| v1::Peer {
                node: node.name.clone(),
                cluster: node.cluster.clone(),
                backbone_ip: ip_string(node.backbone_ip),
                public_key: node.public_key.clone(),
                path_type: path_type.into(),
                endpoint: endpoint.to_owned(),
                keepalive,
                candidates: candidates.iter().map(|c| (*c).to_owned()).collect(),
                ..Default::default()
            });
            assert_eq!(got, want.as_ref(), "{name}");
        }
    }

    #[test]
    fn relay_sessions() {
        let mut case = Case::aws();
        case.no_mapped();
        case.override_path("c1-w2--c3-w2", pin(PathType::WireguardRelay));
        let session = |port, a_ip: &str, b_ip: &str| v1::RelaySession {
            port,
            a_ip: a_ip.to_owned(),
            b_ip: b_ip.to_owned(),
            ..Default::default()
        };
        let want =
            vec![session(51900, "198.51.100.12", "198.51.100.22"), session(51901, "198.51.100.12", "203.0.113.32")];
        assert_eq!(case.plan().relays, HashMap::from([("c1-w1".to_owned(), want)]));
    }

    #[test]
    fn follows_paths_of_other_clusters() {
        let underlay = v1::Path { r#type: PathType::WireguardUnderlay.into(), ..path("c1-w1--c2-w2") };
        for (name, existing, peer, want) in [
            (
                "relay decided by c1",
                Some(relay_path("c1-w2--c2-w2", "c1-w1", 51907)),
                "c1-w2",
                Some("203.0.113.11:51907"),
            ),
            (
                "wireguard underlay decided by c1 without a probe seen by c2",
                Some(underlay),
                "c1-w1",
                Some("10.0.1.11:51820"),
            ),
            ("no path yet", None, "c1-w2", None),
        ] {
            let mut case = Case::aws();
            case.input.cluster = "c2";
            case.input.reach.clear();
            case.input.pairs.clear();
            case.pair("c2-w2", peer);
            case.pair("c2-w1", "c2-w2");
            case.pair("c2-w2", "c2-w1");
            case.paths = existing
                .map(|p| v1::Path { node_a: peer.to_owned(), node_b: "c2-w2".to_owned(), ..p })
                .into_iter()
                .collect();
            let out = case.plan();
            let owned: Vec<_> = out.paths.iter().map(|p| p.meta.name.as_str()).collect();
            assert_eq!(owned, ["c2-w1--c2-w2"], "{name}");
            let got = out.peers["c2-w2"].iter().find(|p| p.node == peer).map(|p| p.endpoint.as_str());
            assert_eq!(got, want, "{name}");
        }
    }

    #[test]
    fn hole_punching() {
        const RELAYED: &str = "wireguard_relay c1-w1:51900";
        let mut planner = Planner::default();
        let mut paths = Vec::new();
        for (at, up, want) in [
            (0, false, "wireguard_direct"),
            (20, false, "wireguard_direct"),
            (29, true, "wireguard_direct"),
            (58, false, "wireguard_direct"),
            (59, false, RELAYED),
            (59 + 5 * 60, true, RELAYED),
            (59 + 10 * 60, false, "wireguard_direct"),
            (89 + 10 * 60, false, RELAYED),
        ] {
            let mut case = Case::aws();
            case.input.pairs.clear();
            case.pair("c1-w2", "c2-w2");
            case.paths = paths;
            case.input.now = T0 + Duration::from_secs(at);
            case.health("c1-w2", "c2-w2", up, 0);
            paths = case.plan_with(&mut planner).paths;
            assert_eq!(summary(&paths[0]), want, "at {at}");
        }

        // A restarted Manager does not interrupt a relayed pair to punch again.
        for (after, want) in [(0, RELAYED), (599, RELAYED), (600, "wireguard_direct")] {
            let mut case = Case::aws();
            case.input.pairs.clear();
            case.pair("c1-w2", "c2-w2");
            case.paths = vec![relay_path("c1-w2--c2-w2", "c1-w1", 51900)];
            let mut planner = Planner::default();
            case.plan_with(&mut planner);
            case.input.now += Duration::from_secs(after);
            assert_eq!(summary(&case.plan_with(&mut planner).paths[0]), want, "{after}s after a restart");
        }
    }

    #[test]
    fn path_health() {
        let now = T0 + Duration::from_secs(60);
        let refreshed = || Some(timestamp(now));
        for (name, old_up, age, up, r#override, want) in [
            ("comes up", false, 1, true, None, (true, 3000, refreshed())),
            ("stays up", true, 30, true, None, (true, 3000, refreshed())),
            ("reported a moment ago", true, 29, true, None, (true, 1000, None)),
            ("down keeps last_ok", true, 1, false, None, (false, 0, None)),
            ("disabled is never up", true, 60, true, Some(disabled()), (false, 0, None)),
        ] {
            let old = MessageField::some(timestamp(now - Duration::from_secs(age)));
            let want = (want.0, want.1, want.2.map_or(old.clone(), MessageField::some));
            let mut case = Case::aws();
            case.input.now = now;
            case.input.pairs.clear();
            case.pair("c1-w1", "c1-w2");
            let (r#override, last_ok) = (r#override.into(), old.clone());
            case.paths = vec![v1::Path { up: old_up, rtt_micros: 1000, last_ok, r#override, ..path("c1-w1--c1-w2") }];
            case.health("c1-w1", "c1-w2", up, 3);
            let got = case.plan().paths.remove(0);
            assert_eq!((got.up, got.rtt_micros, got.last_ok), want, "{name}");
            assert_eq!(got.r#override, case.paths[0].r#override, "{name}");
        }

        // Plans settle although the Hub is behind.
        let (mut case, mut planner) = (Case::aws(), Planner::default());
        case.input.pairs.clear();
        case.pair("c1-w1", "c1-w2");
        let mut last_ok = |at| {
            case.input.now = T0 + Duration::from_secs(at);
            case.health("c1-w1", "c1-w2", true, at);
            system_time(&case.plan_with(&mut planner).paths[0].last_ok).duration_since(T0).unwrap().as_secs()
        };
        assert_eq!([0, 29, 30, 59, 60].map(&mut last_ok), [0, 0, 30, 30, 60]);
    }
}
