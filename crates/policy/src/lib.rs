//! Compiles NetworkPolicies into the flat [`v1::PolicySet`] each node enforces
//! for its Default routing domain.
//!
//! Enforcement happens at the source node only and is stateful: replies of an
//! allowed connection pass through conntrack. A node checks a new packet from
//! src to dst against its PolicySet like this:
//!
//! ```text
//! allowed = (src not in egress_restricted  or some egress_allow entry matches)
//!       and (dst not in ingress_restricted or some ingress_allow entry matches)
//! ```
//!
//! An entry matches when src is inside `entry.src`, dst is inside `entry.dst`
//! (each a single address or a CIDR), and protocol and port match. Protocol
//! `PROTOCOL_UNSPECIFIED` means every protocol (port is then 0); port 0 means
//! every port of the protocol. Entries never mix IPv4 and IPv6.
//!
//! `egress_restricted` only lists containers on the node. `ingress_restricted`
//! lists containers on every node, and `ingress_allow` holds the entries whose
//! src can originate on the node: local container addresses and CIDRs (which
//! also cover host and ingress traffic).

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use atellar_api::{Enumeration, v1};
use atellar_store::matches;
use buffa::Map;
use ipnet::IpNet;

/// A container as policies see it.
#[derive(Clone, Copy, Debug)]
pub struct Endpoint<'a> {
    pub namespace: &'a str,
    pub labels: &'a Map<String, String>,
    /// Node hosting the container; node names are unique across clusters.
    pub node: &'a str,
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
}

/// Every policy with its selectors resolved, so the per-node sets are built
/// without matching selectors again.
#[derive(Debug, Default)]
pub struct Compiled {
    ingress: Vec<Direction>,
    egress: Vec<Direction>,
    ingress_restricted: Vec<String>,
}

/// One policy's ingress or egress side.
#[derive(Debug)]
struct Direction {
    selected: ByNode,
    rules: Vec<Rule>,
}

#[derive(Debug)]
struct Rule {
    peers: ByNode,
    cidrs: Vec<Range>,
    /// Protocol number and port.
    ports: Vec<(i32, i32)>,
}

/// An address or CIDR as it appears in a PolicySet.
#[derive(Clone, Debug)]
struct Range {
    net: IpNet,
    text: String,
}

/// The addresses of a node's containers.
type ByNode = HashMap<String, Vec<Range>>;

/// The containers of every namespace.
type Containers<'a> = HashMap<&'a str, (&'a v1::Namespace, Vec<&'a Endpoint<'a>>)>;

/// Resolves the selectors of every policy in a Default namespace; policies in
/// Private ones are ignored. Their endpoints can still be peers, with the
/// addresses they have in the Default domain.
pub fn compile<'a>(
    policies: impl IntoIterator<Item = &'a v1::NetworkPolicy>,
    namespaces: impl IntoIterator<Item = &'a v1::Namespace>,
    endpoints: &[Endpoint<'_>],
) -> Compiled {
    let mut containers: Containers<'_> =
        namespaces.into_iter().map(|ns| (ns.meta.name.as_str(), (ns, Vec::new()))).collect();
    for ep in endpoints {
        if let Some((_, endpoints)) = containers.get_mut(ep.namespace) {
            endpoints.push(ep);
        }
    }

    let mut compiled = Compiled::default();
    let mut restricted = BTreeSet::new();
    for p in policies {
        let Some((ns, endpoints)) = containers.get(p.meta.namespace.as_str()) else { continue };
        if ns.network_type != v1::NetworkType::Default {
            continue;
        }
        let mut selected = ByNode::new();
        add(&mut selected, endpoints, &p.selector);
        let direction = |rules: &[v1::PolicyRule]| Direction {
            selected: selected.clone(),
            rules: rules.iter().map(|r| compile_rule(r, &p.meta.namespace, &containers)).collect(),
        };
        if p.restrict_ingress {
            compiled.ingress.push(direction(&p.ingress));
            restricted.extend(selected.values().flatten().map(|a| a.text.clone()));
        }
        if p.restrict_egress {
            compiled.egress.push(direction(&p.egress));
        }
    }
    compiled.ingress_restricted = restricted.into_iter().collect();
    compiled
}

fn compile_rule(rule: &v1::PolicyRule, namespace: &str, containers: &Containers<'_>) -> Rule {
    let mut out = Rule { peers: ByNode::new(), cidrs: Vec::new(), ports: vec![(0, 0)] };
    if rule.peers.is_empty() {
        out.cidrs = vec![range(Ipv4Addr::UNSPECIFIED.into(), 0), range(Ipv6Addr::UNSPECIFIED.into(), 0)];
    }
    for peer in &rule.peers {
        if !peer.cidr.is_empty() {
            // An invalid CIDR (rejected by the API) allows nothing.
            out.cidrs.extend(peer.cidr.parse::<IpNet>().map(|cidr| range(cidr.network(), cidr.prefix_len())));
        } else if peer.namespace_selector.is_empty() {
            add(&mut out.peers, &containers[namespace].1, &peer.selector);
        } else {
            for (ns, endpoints) in containers.values() {
                if matches(&peer.namespace_selector, &ns.meta.labels) {
                    add(&mut out.peers, endpoints, &peer.selector);
                }
            }
        }
    }
    if !rule.ports.is_empty() {
        // Like Kubernetes, a port without a protocol means TCP.
        let protocol = |p: &v1::PolicyPort| match p.protocol.to_i32() {
            0 => v1::Protocol::Tcp.to_i32(),
            n => n,
        };
        out.ports = rule.ports.iter().map(|p| (protocol(p), p.port)).collect();
    }
    out
}

/// Adds the endpoints that match `selector`.
fn add(by_node: &mut ByNode, endpoints: &[&Endpoint<'_>], selector: &Map<String, String>) {
    for ep in endpoints.iter().filter(|ep| matches(selector, ep.labels)) {
        let v4 = ep.ipv4.map(|a| range(a.into(), 32));
        let v6 = ep.ipv6.map(|a| range(a.into(), 128));
        by_node.entry(ep.node.to_owned()).or_default().extend(v4.into_iter().chain(v6));
    }
}

/// A single address is written without its prefix length.
fn range(addr: IpAddr, prefix_len: u8) -> Range {
    let net = IpNet::new_assert(addr, prefix_len);
    Range { net, text: if prefix_len == net.max_prefix_len() { addr.to_string() } else { net.to_string() } }
}

impl Compiled {
    /// Whether the policies of `src` let it connect to `dst` with `service`, a
    /// protocol number and a port.
    pub fn allows_egress(&self, src: IpAddr, dst: IpAddr, service: (i32, i32)) -> bool {
        let is = |addr: IpAddr| move |r: &Range| r.net.contains(&addr);
        let mut policies = self.egress.iter().filter(|d| d.selected.values().flatten().any(is(src))).peekable();
        let port = |(protocol, port): &(i32, i32)| {
            *protocol == 0 || (*protocol == service.0 && (*port == 0 || *port == service.1))
        };
        policies.peek().is_none()
            || policies
                .flat_map(|d| &d.rules)
                .any(|r| r.ports.iter().any(port) && r.peers.values().flatten().chain(&r.cidrs).any(is(dst)))
    }

    /// The PolicySet `node` enforces.
    pub fn node(&self, node: &str) -> v1::PolicySet {
        let mut egress_restricted = BTreeSet::new();
        let (mut egress, mut ingress) = (Entries::default(), Entries::default());
        for d in &self.egress {
            let Some(local) = d.selected.get(node) else { continue };
            egress_restricted.extend(local.iter().map(|a| a.text.as_str()));
            for r in &d.rules {
                egress.allow(local, r.peers.values().flatten().chain(&r.cidrs), &r.ports);
            }
        }
        for d in &self.ingress {
            for r in &d.rules {
                let sources = r.peers.get(node).into_iter().flatten().chain(&r.cidrs);
                ingress.allow(sources, d.selected.values().flatten(), &r.ports);
            }
        }
        v1::PolicySet {
            egress_restricted: egress_restricted.into_iter().map(str::to_owned).collect(),
            egress_allow: egress.into_messages(),
            ingress_restricted: self.ingress_restricted.clone(),
            ingress_allow: ingress.into_messages(),
            ..Default::default()
        }
    }
}

/// Source, destination, protocol and port of every entry, in output order.
#[derive(Default)]
struct Entries<'a>(BTreeSet<(&'a str, &'a str, i32, i32)>);

impl<'a> Entries<'a> {
    /// Allows every source to reach every destination of the same family.
    fn allow(
        &mut self,
        sources: impl IntoIterator<Item = &'a Range>,
        destinations: impl Iterator<Item = &'a Range> + Clone,
        ports: &[(i32, i32)],
    ) {
        for src in sources {
            for dst in destinations.clone().filter(|dst| dst.net.addr().is_ipv4() == src.net.addr().is_ipv4()) {
                self.0.extend(ports.iter().map(|(protocol, port)| (&*src.text, &*dst.text, *protocol, *port)));
            }
        }
    }

    fn into_messages(self) -> Vec<v1::PolicyEntry> {
        let message = |(src, dst, protocol, port): (&str, &str, i32, i32)| v1::PolicyEntry {
            src: src.to_owned(),
            dst: dst.to_owned(),
            protocol: protocol.into(),
            port,
            ..Default::default()
        };
        self.0.into_iter().map(message).collect()
    }
}

#[cfg(test)]
mod tests {
    use atellar_api::v1::{NetworkType, Protocol};

    use super::*;

    const TCP: Protocol = Protocol::Tcp;
    const UDP: Protocol = Protocol::Udp;
    const EVERY: Protocol = Protocol::Unspecified;

    fn labels(entries: &[(&str, &str)]) -> Map<String, String> {
        entries.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
    }

    fn app(name: &str) -> Map<String, String> {
        labels(&[("app", name)])
    }

    fn namespaces() -> Vec<v1::Namespace> {
        let namespace = |name: &str, network_type: NetworkType, team| v1::Namespace {
            meta: v1::Meta { name: name.to_owned(), labels: labels(&[("team", team)]), ..Default::default() }.into(),
            network_type: network_type.into(),
            ..Default::default()
        };
        vec![
            namespace("web", NetworkType::Default, "a"),
            namespace("db", NetworkType::Default, "b"),
            // Private, with labels that Default selectors would match.
            namespace("priv", NetworkType::Private, "a"),
        ]
    }

    fn policy(namespace: &str, selector: Map<String, String>) -> v1::NetworkPolicy {
        let meta = v1::Meta { name: "p".to_owned(), namespace: namespace.to_owned(), ..Default::default() };
        v1::NetworkPolicy { meta: meta.into(), selector, ..Default::default() }
    }

    fn ingress(p: v1::NetworkPolicy, ingress: Vec<v1::PolicyRule>) -> v1::NetworkPolicy {
        v1::NetworkPolicy { restrict_ingress: true, ingress, ..p }
    }

    fn egress(p: v1::NetworkPolicy, egress: Vec<v1::PolicyRule>) -> v1::NetworkPolicy {
        v1::NetworkPolicy { restrict_egress: true, egress, ..p }
    }

    fn rule(peers: Vec<v1::PolicyPeer>, ports: &[(Protocol, i32)]) -> v1::PolicyRule {
        let port = |(protocol, port): &(Protocol, i32)| v1::PolicyPort {
            protocol: (*protocol).into(),
            port: *port,
            ..Default::default()
        };
        v1::PolicyRule { peers, ports: ports.iter().map(port).collect(), ..Default::default() }
    }

    fn pods(selector: Map<String, String>) -> v1::PolicyPeer {
        v1::PolicyPeer { selector, ..Default::default() }
    }

    fn team(name: &str, selector: Map<String, String>) -> v1::PolicyPeer {
        v1::PolicyPeer { namespace_selector: labels(&[("team", name)]), selector, ..Default::default() }
    }

    fn cidr(cidr: &str) -> v1::PolicyPeer {
        v1::PolicyPeer { cidr: cidr.to_owned(), ..Default::default() }
    }

    fn api_from_team_a() -> Vec<v1::PolicyRule> {
        vec![rule(vec![team("a", app("api"))], &[(TCP, 5432)])]
    }

    type Entry = (&'static str, &'static str, Protocol, i32);

    fn set(
        egress_restricted: &[&str],
        egress_allow: &[Entry],
        ingress_restricted: &[&str],
        ingress_allow: &[Entry],
    ) -> v1::PolicySet {
        let strings = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect();
        let entries = |list: &[Entry]| {
            let entry = |(src, dst, protocol, port): &Entry| v1::PolicyEntry {
                src: (*src).to_owned(),
                dst: (*dst).to_owned(),
                protocol: (*protocol).into(),
                port: *port,
                ..Default::default()
            };
            list.iter().map(entry).collect()
        };
        v1::PolicySet {
            egress_restricted: strings(egress_restricted),
            egress_allow: entries(egress_allow),
            ingress_restricted: strings(ingress_restricted),
            ingress_allow: entries(ingress_allow),
            ..Default::default()
        }
    }

    #[test]
    fn compiles() {
        let (web, api, db) = (app("web"), app("api"), app("db"));
        let endpoint = |namespace, labels, node, ipv4: &str, ipv6: &str| Endpoint {
            namespace,
            labels,
            node,
            ipv4: Some(ipv4.parse().unwrap()),
            ipv6: Some(ipv6.parse().unwrap()),
        };
        let mut endpoints = [
            endpoint("web", &web, "n1", "10.0.0.1", "fd00::1"),
            endpoint("web", &web, "n2", "10.0.0.2", "fd00::2"),
            endpoint("web", &api, "n1", "10.0.0.3", "fd00::3"),
            endpoint("db", &db, "n2", "10.0.1.1", "fd00:1::1"),
            endpoint("priv", &db, "n2", "10.0.0.8", "fd00::8"),
            // Without an address in the Default domain.
            Endpoint { ipv4: None, ipv6: None, ..endpoint("priv", &api, "n1", "10.0.0.9", "fd00::9") },
        ];
        let db_addresses = ["10.0.1.1", "fd00:1::1"];
        let any = Map::default;
        let cases = [
            ("no policies", "n1", vec![], set(&[], &[], &[], &[])),
            (
                "ingress with namespace selector, source local",
                "n1",
                vec![ingress(policy("db", app("db")), api_from_team_a())],
                set(
                    &[],
                    &[],
                    &db_addresses,
                    &[("10.0.0.3", "10.0.1.1", TCP, 5432), ("fd00::3", "fd00:1::1", TCP, 5432)],
                ),
            ),
            (
                "ingress entries only for sources local to the node",
                "n2",
                vec![ingress(policy("db", app("db")), api_from_team_a())],
                set(&[], &[], &db_addresses, &[]),
            ),
            (
                "egress to remote peers with port defaults",
                "n1",
                vec![egress(policy("web", app("api")), vec![rule(vec![team("b", any())], &[(UDP, 53), (EVERY, 80)])])],
                set(
                    &["10.0.0.3", "fd00::3"],
                    &[
                        ("10.0.0.3", "10.0.1.1", TCP, 80),
                        ("10.0.0.3", "10.0.1.1", UDP, 53),
                        ("fd00::3", "fd00:1::1", TCP, 80),
                        ("fd00::3", "fd00:1::1", UDP, 53),
                    ],
                    &[],
                    &[],
                ),
            ),
            (
                "egress of remote containers is not enforced here",
                "n2",
                vec![egress(policy("web", app("api")), vec![rule(vec![team("b", any())], &[])])],
                set(&[], &[], &[], &[]),
            ),
            (
                "label selector in the policy namespace, every protocol and port",
                "n1",
                vec![ingress(policy("web", app("web")), vec![rule(vec![pods(app("api"))], &[])])],
                set(
                    &[],
                    &[],
                    &["10.0.0.1", "10.0.0.2", "fd00::1", "fd00::2"],
                    &[
                        ("10.0.0.3", "10.0.0.1", EVERY, 0),
                        ("10.0.0.3", "10.0.0.2", EVERY, 0),
                        ("fd00::3", "fd00::1", EVERY, 0),
                        ("fd00::3", "fd00::2", EVERY, 0),
                    ],
                ),
            ),
            (
                "egress CIDR peers pair only with the same family",
                "n1",
                vec![egress(
                    policy("web", app("web")),
                    vec![rule(
                        vec![cidr("10.1.2.3/8"), cidr("2001:db8::/32"), cidr("192.0.2.7/32"), cidr("bogus")],
                        &[(TCP, 443)],
                    )],
                )],
                set(
                    &["10.0.0.1", "fd00::1"],
                    &[
                        ("10.0.0.1", "10.0.0.0/8", TCP, 443),
                        ("10.0.0.1", "192.0.2.7", TCP, 443),
                        ("fd00::1", "2001:db8::/32", TCP, 443),
                    ],
                    &[],
                    &[],
                ),
            ),
            (
                "ingress CIDR peers apply on every node",
                "n3",
                vec![ingress(policy("db", any()), vec![rule(vec![cidr("203.0.113.0/24")], &[])])],
                set(&[], &[], &db_addresses, &[("203.0.113.0/24", "10.0.1.1", EVERY, 0)]),
            ),
            (
                "rule without peers allows anywhere",
                "n2",
                vec![ingress(policy("db", any()), vec![rule(vec![], &[(TCP, 5432)])])],
                set(&[], &[], &db_addresses, &[("0.0.0.0/0", "10.0.1.1", TCP, 5432), ("::/0", "fd00:1::1", TCP, 5432)]),
            ),
            (
                "empty selector and no rules deny everything",
                "n1",
                vec![egress(ingress(policy("web", any()), vec![]), vec![])],
                set(
                    &["10.0.0.1", "10.0.0.3", "fd00::1", "fd00::3"],
                    &[],
                    &["10.0.0.1", "10.0.0.2", "10.0.0.3", "fd00::1", "fd00::2", "fd00::3"],
                    &[],
                ),
            ),
            (
                "overlapping policies are merged and deduplicated",
                "n1",
                vec![
                    ingress(policy("db", app("db")), api_from_team_a()),
                    ingress(policy("db", any()), api_from_team_a()),
                ],
                set(
                    &[],
                    &[],
                    &db_addresses,
                    &[("10.0.0.3", "10.0.1.1", TCP, 5432), ("fd00::3", "fd00:1::1", TCP, 5432)],
                ),
            ),
            (
                "rules without the restrict flag are ignored",
                "n1",
                vec![v1::NetworkPolicy {
                    ingress: vec![rule(vec![], &[])],
                    egress: vec![rule(vec![], &[])],
                    ..policy("web", any())
                }],
                set(&[], &[], &[], &[]),
            ),
            (
                "private and unknown namespaces are ignored",
                "n1",
                vec![
                    egress(ingress(policy("priv", any()), vec![]), vec![]),
                    egress(ingress(policy("gone", any()), vec![]), vec![]),
                ],
                set(&[], &[], &[], &[]),
            ),
        ];
        let mut namespaces = namespaces();
        // Input order must not change the output.
        for _ in 0..2 {
            for (name, node, policies, want) in &cases {
                assert_eq!(compile(policies, &namespaces, &endpoints).node(node), *want, "{name}");
                assert_eq!(compile(policies.iter().rev(), &namespaces, &endpoints).node(node), *want, "{name}");
            }
            namespaces.reverse();
            endpoints.reverse();
        }
    }

    #[test]
    fn egress_to_one_address() {
        let (web, db) = (app("web"), app("db"));
        let endpoint = |namespace, labels, ipv4: &str| Endpoint {
            namespace,
            labels,
            node: "n1",
            ipv4: Some(ipv4.parse().unwrap()),
            ipv6: None,
        };
        // The last one is Private and has an alias.
        let endpoints =
            [endpoint("web", &web, "10.0.0.1"), endpoint("db", &db, "10.0.1.1"), endpoint("priv", &db, "10.0.0.8")];
        let any = Map::default;
        let to = |peers, ports: &[(Protocol, i32)]| vec![egress(policy("web", any()), vec![rule(peers, ports)])];
        for (name, policies, src, want) in [
            ("no policy", vec![], "10.0.0.1", true),
            ("only ingress", vec![ingress(policy("web", any()), vec![])], "10.0.0.1", true),
            ("nothing allowed", vec![egress(policy("web", any()), vec![])], "10.0.0.1", false),
            ("another source", vec![egress(policy("web", any()), vec![])], "10.0.1.1", true),
            ("anywhere", to(vec![], &[]), "10.0.0.1", true),
            ("the labels of its namespace", to(vec![team("a", app("db"))], &[]), "10.0.0.1", true),
            ("another namespace", to(vec![team("b", app("db"))], &[]), "10.0.0.1", false),
            ("its alias", to(vec![cidr("10.0.0.8/32")], &[(TCP, 5432)]), "10.0.0.1", true),
            ("another port", to(vec![cidr("10.0.0.0/8")], &[(TCP, 80)]), "10.0.0.1", false),
            ("another protocol", to(vec![cidr("10.0.0.0/8")], &[(UDP, 5432)]), "10.0.0.1", false),
            ("a protocol", to(vec![cidr("10.0.0.0/8")], &[(TCP, 0)]), "10.0.0.1", true),
        ] {
            let compiled = compile(&policies, &namespaces(), &endpoints);
            let service = (TCP.to_i32(), 5432);
            assert_eq!(
                compiled.allows_egress(src.parse().unwrap(), "10.0.0.8".parse().unwrap(), service),
                want,
                "{name}"
            );
        }
    }

    #[test]
    fn single_family_endpoints() {
        let none = Map::default();
        let v4 = Endpoint {
            namespace: "web",
            labels: &none,
            node: "n1",
            ipv4: Some(Ipv4Addr::new(10, 0, 0, 1)),
            ipv6: None,
        };
        let v6 = Endpoint { ipv4: None, ipv6: Some("fd00::2".parse().unwrap()), ..v4 };
        let policies = [egress(policy("web", none.clone()), vec![rule(vec![pods(none.clone())], &[])])];
        let want = set(
            &["10.0.0.1", "fd00::2"],
            &[("10.0.0.1", "10.0.0.1", EVERY, 0), ("fd00::2", "fd00::2", EVERY, 0)],
            &[],
            &[],
        );
        assert_eq!(compile(&policies, &namespaces(), &[v4, v6]).node("n1"), want);
    }
}
