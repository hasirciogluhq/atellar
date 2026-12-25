//! The tests build a node with the endpoint crate and check behavior end to
//! end. The node runs with strict reverse path filtering to show the design
//! works with it.

use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::{Read, Write},
    net::Ipv4Addr,
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};

use atellar_endpoint::{
    Domain,
    testing::{Node, ask, ask_vrf, dial_tcp, echo, in_netns, serve_tcp},
    vrf_name,
};
use nix::libc::{IPPROTO_TCP, IPPROTO_UDP};

use super::*;

const TCP: u8 = IPPROTO_TCP as u8;
const UDP: u8 = IPPROTO_UDP as u8;

/// Runs a command with `input` in the namespace of the calling thread.
fn run(command: &str, input: &str) -> String {
    let mut words = command.split_whitespace();
    let mut child = Command::new(words.next().unwrap())
        .args(words)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{command}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

struct TestNode {
    node: Node,
    ns: HashMap<&'static str, PathBuf>,
}

impl TestNode {
    async fn new(domains: &[Domain]) -> Self {
        let node = Node::new().await;
        for f in ["all", "default"] {
            fs::write(format!("/proc/sys/net/ipv4/conf/{f}/rp_filter"), "1").unwrap();
        }
        for d in domains {
            node.endpoints.ensure_domain(*d).await.unwrap();
        }
        Self { node, ns: HashMap::new() }
    }

    /// Adds containers that answer on UDP port 7. A mark on the packets of
    /// their host veth stands in for from_container.
    async fn containers(&mut self, list: &[(&'static str, Domain, &str, &str)]) {
        let mut rules = String::new();
        for (name, domain, v4, v6) in list {
            let (netns, _) = self.node.container(name, domain.id, v4, v6).await;
            echo(&netns, name, "[::]:7").await;
            self.ns.insert(name, netns);
            rules += &format!("iifname {name} meta mark set {};", domain.zone);
        }
        run(
            "nft -f -",
            &format!(
                "table inet atltest {{ chain marks {{ type filter hook prerouting priority -350; {rules} }}; }}\n"
            ),
        );
    }

    /// Connects the node through uplink up0 (192.0.2.1, 2001:db8::1) to a
    /// namespace answering on 198.51.100.1 and 2001:db8:5::1.
    async fn internet(&mut self) {
        let inet = self.node.netns("inet").await;
        run(&format!("ip link add up0 type veth peer name eth0 netns {}", inet.display()), "");
        run(
            "ip -batch -",
            "addr add 192.0.2.1/24 dev up0
             addr add 2001:db8::1/64 dev up0 nodad
             link set up0 up",
        );
        in_netns(&inet, || {
            run(
                "ip -batch -",
                "addr add 192.0.2.254/24 dev eth0
                 addr add 2001:db8::fe/64 dev eth0 nodad
                 link set eth0 up
                 addr add 198.51.100.1/32 dev lo
                 addr add 2001:db8:5::1/128 dev lo nodad
                 link set lo up",
            );
            Ok(())
        })
        .await
        .unwrap();
        run("ip route add default via 192.0.2.254", "");
        run("ip -6 route add default via 2001:db8::fe", "");
        // Unconnected sockets answer from the primary address: one per address.
        echo(&inet, "inet", "198.51.100.1:7").await;
        echo(&inet, "inet", "[2001:db8:5::1]:7").await;
        self.ns.insert("inet", inet);
    }

    /// The answer of `to` to a datagram from `from`, empty without one.
    async fn ask_from(&self, from: &str, port: u16, to: &str) -> String {
        ask(&self.ns[from], port, to).await.map(|(answer, _)| answer).unwrap_or_default()
    }

    /// Checks that the answer starts with `want`; an empty `want` expects no
    /// answer.
    async fn check(&self, from: &str, to: &str, want: &str) {
        let answer = self.ask_from(from, 0, to).await;
        assert!(
            answer.starts_with(want) && want.is_empty() == answer.is_empty(),
            "{from} -> {to}: answer {answer:?}, want {want:?}"
        );
    }
}

/// Source, destination and zone of the IPv4 connections.
fn connections() -> Vec<(Ipv4Addr, Ipv4Addr, u16)> {
    const CTA_ZONE: u16 = 18;
    let flow = |entry: conntrack::Entry| {
        let addr = |kind| {
            let addr = entry.attr(&[conntrack::CTA_TUPLE_ORIG, conntrack::CTA_TUPLE_IP, kind])?;
            Some(Ipv4Addr::from(<[u8; 4]>::try_from(addr).ok()?))
        };
        let zone = entry.attr(&[CTA_ZONE]).map_or(0, |z| u16::from_be_bytes([z[0], z[1]]));
        Some((addr(1)?, addr(2)?, zone))
    };
    conntrack::list(0).unwrap().into_iter().filter_map(flow).collect()
}

fn public(zone: u16, proto: u8, addr: &str, ports: RangeInclusive<u16>, target: u16) -> PublicPort {
    PublicPort { zone, addr: addr.parse().unwrap(), proto, ports, target }
}

fn domain(id: u32, zone: u16, egress: bool) -> Domain {
    Domain { id, zone, egress, public: false }
}

fn zone(d: Domain) -> Zone {
    Zone { zone: d.zone, vrf: vrf_name(d.id), egress: d.egress }
}

fn service(zone: u16, proto: u8, addr: &str, backends: &[&str]) -> Service {
    Service {
        zone,
        proto,
        addr: addr.parse().unwrap(),
        backends: backends.iter().map(|b| b.parse().unwrap()).collect(),
    }
}

fn grant(zone: u16, proto: u8, addr: &str, backend: &str, sources: &[&str]) -> Grant {
    Grant {
        service: service(zone, proto, addr, &[backend]),
        sources: sources.iter().map(|s| s.parse().unwrap()).collect(),
    }
}

fn entry(src: &str, dst: &str, proto: Option<u8>, port: i32) -> v1::PolicyEntry {
    let protocol = match proto {
        None => v1::Protocol::Unspecified,
        Some(TCP) => v1::Protocol::Tcp,
        Some(_) => v1::Protocol::Udp,
    };
    v1::PolicyEntry { src: src.into(), dst: dst.into(), protocol: protocol.into(), port, ..Default::default() }
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

/// `nft --debug=netlink list ruleset` without what differs between runs:
/// handles and the order of hash set elements.
fn bytecode() -> String {
    let listing = run("nft -n --debug=netlink list ruleset", "");
    let (bytecode, _) = listing.split_once("table inet").unwrap();
    let mut out = Vec::new();
    let mut elements = BTreeSet::new();
    for line in bytecode.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.starts_with("element ") {
            elements.insert(line.to_owned());
            continue;
        }
        out.extend(std::mem::take(&mut elements));
        let words = if line.starts_with("inet ") { 3 } else { usize::MAX };
        out.push(line.split(' ').take(words).collect::<Vec<_>>().join(" "));
    }
    out.extend(elements);
    out.join("\n") + "\n"
}

/// testdata/ruleset.txt is the expected listing of the table for this state.
#[tokio::test]
#[ignore = "needs root"]
async fn matches_the_listing() {
    let _node = Node::new().await;
    let policy = v1::PolicySet {
        egress_restricted: strings(&["10.1.0.3", "10.1.0.4", "fd11::3", "fd11::4"]),
        egress_allow: vec![
            entry("10.1.0.4", "10.1.0.0/24", None, 0),
            entry("fd11::4", "fd11::/64", None, 0),
            entry("10.1.0.3", "0.0.0.0/0", Some(UDP), 0),
            entry("10.1.0.3", "10.2.0.0/15", Some(TCP), 443),
        ],
        ingress_restricted: strings(&["10.1.0.3", "fd11::3"]),
        ingress_allow: vec![
            entry("10.1.0.2", "10.1.0.3", Some(UDP), 7),
            entry("fd11::2", "fd11::3", Some(UDP), 7),
            entry("10.3.0.0/16", "10.1.0.3", Some(TCP), 80),
            entry("fd12::/48", "fd11::3", Some(TCP), 0),
        ],
        ..Default::default()
    };
    let state = State {
        zones: vec![zone(domain(1, 1, true)), zone(domain(100, 5, true)), zone(domain(200, 6, false))],
        services: vec![
            service(1, TCP, "10.96.0.10:80", &["10.0.0.3:8080", "10.0.0.4:8080"]),
            service(1, TCP, "[fd96::10]:80", &["[fd10::3]:8080", "[fd10::4]:8080"]),
            service(1, UDP, "10.96.0.10:53", &["10.0.0.3:5353"]),
            service(5, UDP, "10.96.0.11:53", &[]),
            service(5, TCP, "[fd96::11]:443", &[]),
        ],
        grants: vec![
            grant(6, TCP, "10.1.9.7:80", "10.0.0.2:8080", &["10.1.0.2"]),
            grant(6, TCP, "[fd11::907]:80", "[fd10::2]:8080", &["fd11::2"]),
        ],
        public: Vec::new(),
        addresses: Vec::new(),
        default_zone: Some(1),
        policy: Some(&policy),
        backbone: strings(&["atl-wg", "eth1"]),
    };
    apply(&state).unwrap();
    let got = bytecode();
    let want = include_str!("../testdata/ruleset.txt");
    for (i, (got, want)) in got.lines().zip(want.lines()).enumerate() {
        assert_eq!(got, want, "line {}", i + 1);
    }
    assert_eq!(got.lines().count(), want.lines().count());
    // nft shows values in their byte order.
    let listing = run("nft list table inet atellar", "");
    for want in ["\"atl-vrf100\" : 0x00000005", "elements = { \"eth1\"", "1 : 10.0.0.4 . 8080"] {
        assert!(listing.contains(want), "listing lacks {want}: {listing}");
    }
}

#[tokio::test]
#[ignore = "needs root"]
async fn egress() {
    let (p, mut q) = (domain(100, 5, true), domain(200, 6, true));
    let mut t = TestNode::new(&[p, q]).await;
    // Domains created before the uplink copy no default route: create both
    // again once it exists, as the agent does when the host routes change.
    t.internet().await;
    for d in [p, q] {
        t.node.endpoints.ensure_domain(d).await.unwrap();
    }
    t.containers(&[("atlp1", p, "10.0.0.2", "fd10::2"), ("atlq1", q, "10.0.0.2", "fd10::2")]).await;
    apply(&State { zones: vec![zone(p), zone(q)], ..Default::default() }).unwrap();

    // Same address and port in two domains: masquerade keeps them apart.
    for (to, via) in [("198.51.100.1:7", "inet 192.0.2.1:"), ("[2001:db8:5::1]:7", "inet [2001:db8::1]:")] {
        let (a, b) = (t.ask_from("atlp1", 40000, to).await, t.ask_from("atlq1", 40000, to).await);
        assert!(a.starts_with(via) && b.starts_with(via) && a != b, "-> {to}: {a:?} and {b:?}, want distinct {via}");
    }

    q.egress = false;
    t.node.endpoints.ensure_domain(q).await.unwrap();
    apply(&State { zones: vec![zone(p), zone(q)], ..Default::default() }).unwrap();
    t.check("atlq1", "198.51.100.1:7", "").await;
    t.check("atlp1", "198.51.100.1:7", "inet 192.0.2.1:").await;
}

#[tokio::test]
#[ignore = "needs root"]
async fn zones() {
    let (p, q) = (domain(100, 5, false), domain(200, 6, false));
    let mut t = TestNode::new(&[p, q]).await;
    t.containers(&[
        ("atlp1", p, "10.0.0.2", "fd10::2"),
        ("atlp2", p, "10.0.0.3", "fd10::3"),
        ("atlq1", q, "10.0.0.2", "fd10::2"),
        ("atlq2", q, "10.0.0.3", "fd10::3"),
    ])
    .await;
    apply(&State { zones: vec![zone(p), zone(q)], ..Default::default() }).unwrap();

    for (from, to) in [("atlp1", "atlp2"), ("atlq1", "atlq2")] {
        assert_eq!(t.ask_from(from, 40001, "10.0.0.3:7").await, format!("{to} 10.0.0.2:40001"), "{from}");
    }
    let answer = ask_vrf("atl-vrf200", "10.0.0.3:7").await.unwrap_or_default();
    assert!(answer.starts_with("atlq2 169.254.1.53:"), "host socket in atl-vrf200: {answer:?}");

    let flows = connections();
    for (src, zone) in [("10.0.0.2", 5), ("10.0.0.2", 6), ("169.254.1.53", 6)] {
        let flow = (src.parse().unwrap(), "10.0.0.3".parse().unwrap(), zone);
        assert!(flows.contains(&flow), "no flow {flow:?}: {flows:?}");
    }
}

#[tokio::test]
#[ignore = "needs root"]
async fn services() {
    let d = domain(100, 5, true);
    let mut t = TestNode::new(&[d]).await;
    t.containers(&[("atlp1", d, "10.0.0.2", "fd10::2"), ("atlp2", d, "10.0.0.3", "fd10::3")]).await;
    echo(&t.ns["atlp2"], "second", "[::]:8").await;
    apply(&State {
        zones: vec![zone(d)],
        services: vec![
            service(5, UDP, "10.96.0.10:80", &["10.0.0.3:7"]),
            service(5, UDP, "[fd96::10]:80", &["[fd10::3]:7"]),
            service(5, UDP, "10.96.0.11:80", &[]),
            service(5, UDP, "10.96.0.12:80", &["10.0.0.3:7", "10.0.0.3:8"]),
        ],
        ..Default::default()
    })
    .unwrap();

    for (from, to, want) in [
        ("atlp1", "10.96.0.10:80", "atlp2 10.0.0.2:"),
        ("atlp1", "[fd96::10]:80", "atlp2 [fd10::2]:"),
        ("atlp2", "10.96.0.10:80", "atlp2 169.254.1.2:"),    // hairpin
        ("atlp2", "[fd96::10]:80", "atlp2 [fd00:a7e1::2]:"), // hairpin
    ] {
        let (answer, source) = ask(&t.ns[from], 0, to).await.unwrap_or_else(|| panic!("{from} -> {to}: no answer"));
        assert!(answer.starts_with(want), "{from} -> {to}: {answer:?}, want {want:?}");
        assert_eq!(source.to_string(), to, "source of the answer to {from}");
    }
    t.check("atlp1", "10.96.0.11:80", "").await; // no backends
    t.check("atlp1", "10.96.0.10:81", "").await; // other port
    let mut seen = BTreeSet::new();
    for _ in 0..20 {
        seen.extend(t.ask_from("atlp1", 0, "10.96.0.12:80").await.split(' ').next().map(str::to_owned));
    }
    assert!(seen.contains("atlp2") && seen.contains("second"), "backends answering 10.96.0.12: {seen:?}");
}

#[tokio::test]
#[ignore = "needs root"]
async fn policy() {
    let d = domain(1, 1, false);
    let mut t = TestNode::new(&[d]).await;
    t.containers(&[
        ("atld1", d, "10.1.0.2", "fd11::2"),
        ("atld2", d, "10.1.0.3", "fd11::3"),
        ("atld3", d, "10.1.0.4", "fd11::4"),
    ])
    .await;
    for (name, netns) in &t.ns {
        echo(netns, name, "[::]:8").await;
    }
    serve_tcp(&t.node.path, 53).await;
    let policy = v1::PolicySet {
        // d2 and d3 have restricted egress, d3 may reach its /24 (/64).
        egress_restricted: strings(&["10.1.0.3", "10.1.0.4", "fd11::3", "fd11::4"]),
        egress_allow: vec![entry("10.1.0.4", "10.1.0.0/24", None, 0), entry("fd11::4", "fd11::/64", None, 0)],
        // d2 accepts only d1 on UDP 7.
        ingress_restricted: strings(&["10.1.0.3", "fd11::3"]),
        ingress_allow: vec![
            entry("10.1.0.2", "10.1.0.3", Some(UDP), 7),
            entry("fd11::2", "fd11::3", Some(UDP), 7),
            // A single source inside a source range must not break the set.
            entry("10.9.0.0/16", "10.1.0.3", Some(UDP), 9),
            entry("10.9.1.1", "10.1.0.3", Some(UDP), 9),
        ],
        ..Default::default()
    };
    let mut state = State { zones: vec![zone(d)], default_zone: Some(1), policy: Some(&policy), ..Default::default() };
    apply(&state).unwrap();
    apply(&state).unwrap();

    for (from, to, want) in [
        ("atld1", "10.1.0.3:7", "atld2"), // allowed; the reply passes although d2's egress is restricted
        ("atld1", "[fd11::3]:7", "atld2"),
        ("atld1", "10.1.0.3:8", ""), // other port
        ("atld1", "[fd11::3]:8", ""),
        ("atld3", "10.1.0.3:7", ""), // d2 does not accept d3
        ("atld3", "10.1.0.2:7", "atld1"),
        ("atld3", "[fd11::2]:7", "atld1"),
        ("atld2", "10.1.0.2:7", ""), // d2 may not start connections
        ("atld2", "[fd11::2]:7", ""),
        ("atld1", "10.1.0.4:8", "atld3"),
    ] {
        t.check(from, to, want).await;
    }
    // The DNS server of the node stays reachable for restricted containers.
    for to in ["169.254.1.53:53", "[fd00:a7e1::53]:53"] {
        assert!(dial_tcp(&t.ns["atld2"], to).await, "atld2 cannot reach the node at {to}");
    }
    // A host socket in the Default VRF is never filtered.
    let answer = ask_vrf("atl-vrf1", "10.1.0.3:8").await.unwrap_or_default();
    assert!(answer.starts_with("atld2 "), "host socket -> d2: {answer:?}");

    // The next apply replaces the policy.
    state.policy = None;
    apply(&state).unwrap();
    t.check("atld2", "10.1.0.2:7", "atld1").await;
    t.check("atld3", "10.1.0.3:8", "atld2").await;
}

/// Two domains with equal addresses, granted to one container of the Default
/// domain.
#[tokio::test]
#[ignore = "needs root"]
async fn grants() {
    let (d, p, q) = (domain(1, 1, true), domain(100, 5, true), domain(200, 6, false));
    let mut t = TestNode::new(&[d, p, q]).await;
    t.containers(&[
        ("atld1", d, "10.1.0.2", "fd11::2"),
        ("atld2", d, "10.1.0.3", "fd11::3"),
        ("atlp1", p, "10.7.0.2", "fd17::2"),
        ("atlq1", q, "10.7.0.2", "fd17::2"),
        // Equal to a granted address: a domain may use any private range.
        ("atlq2", q, "10.1.9.7", "fd11::907"),
    ])
    .await;
    for name in ["atlp1", "atlq1"] {
        echo(&t.ns[name], name, "[::]:8").await;
        serve_tcp(&t.ns[name], 80).await;
    }
    serve_tcp(&t.ns["atld1"], 80).await;
    let mut state = State {
        zones: vec![zone(d), zone(p), zone(q)],
        default_zone: Some(1),
        policy: Some(&v1::PolicySet::default()),
        ..Default::default()
    };
    let (v4, v6) = ("10.1.0.2", "fd11::2");
    let granted = vec![
        grant(5, UDP, "10.1.9.7:7", "10.7.0.2:7", &[v4, v6]),
        grant(5, TCP, "10.1.9.7:80", "10.7.0.2:80", &[v4]),
        grant(6, UDP, "10.1.9.8:7", "10.7.0.2:7", &[v4]),
        grant(6, TCP, "10.1.9.8:80", "10.7.0.2:80", &[v4]),
        grant(5, UDP, "[fd11::907]:7", "[fd17::2]:7", &[v4, v6]),
        grant(5, TCP, "[fd11::907]:80", "[fd17::2]:80", &[v6]),
        grant(6, UDP, "[fd11::908]:7", "[fd17::2]:7", &[v6]),
        // A Service address, whose port differs from the container's.
        grant(6, UDP, "10.96.0.10:53", "10.7.0.2:7", &[v4]),
        // Granted to nobody.
        grant(5, UDP, "10.1.9.7:9", "10.7.0.2:7", &[]),
    ];
    state.grants = granted.clone();
    apply(&state).unwrap();

    for (from, to, want) in [
        ("atld1", "10.1.9.7:7", "atlp1 169.254.1.4:"),
        ("atld1", "10.1.9.8:7", "atlq1 169.254.1.4:"),
        ("atld1", "[fd11::907]:7", "atlp1 [fd00:a7e1::4]:"),
        ("atld1", "[fd11::908]:7", "atlq1 [fd00:a7e1::4]:"),
        ("atld1", "10.96.0.10:53", "atlq1 169.254.1.4:"),
        ("atld1", "10.1.9.7:8", ""), // other port
        ("atld1", "10.1.9.7:9", ""),
        ("atld1", "[fd11::907]:8", ""),
        ("atld1", "10.7.0.2:7", ""), // the target's own address
        ("atld1", "[fd17::2]:7", ""),
        ("atld2", "10.1.9.7:7", ""), // not granted
        ("atld2", "[fd11::907]:7", ""),
        ("atld2", "10.96.0.10:53", ""),
        ("atlp1", "10.1.0.2:7", ""), // reverse direction
        ("atlp1", "[fd11::2]:7", ""),
        ("atlp1", "169.254.1.4:7", ""),
        ("atlp1", "[fd00:a7e1::4]:7", ""),
        ("atlq1", "169.254.1.4:7", ""),
        ("atlp1", "10.1.9.8:7", ""),                // from one domain to the other
        ("atlq1", "10.1.9.7:7", "atlq2 10.7.0.2:"), // its own container
        ("atlq1", "[fd11::907]:7", "atlq2 [fd17::2]:"),
    ] {
        t.check(from, to, want).await;
    }
    // The same source port to equal targets of two domains.
    for (to, want) in [("10.1.9.7:7", "atlp1"), ("10.1.9.8:7", "atlq1")] {
        assert!(t.ask_from("atld1", 40000, to).await.starts_with(want), "-> {to}");
    }
    for (from, to, want) in [
        ("atld1", "10.1.9.7:80", true),
        ("atld1", "10.1.9.8:80", true),
        ("atld1", "[fd11::907]:80", true),
        ("atld2", "10.1.9.7:80", false),
        ("atlp1", "169.254.1.4:80", false),
    ] {
        assert_eq!(dial_tcp(&t.ns[from], to).await, want, "{from} -> {to}");
    }

    // A connection of p answers only packets from p: q has a container with
    // the same address.
    let socket = |ns: &str, addr: &'static str| {
        in_netns(&t.ns[ns], move || {
            let socket = std::net::UdpSocket::bind(addr)?;
            socket.set_read_timeout(Some(Duration::from_millis(500)))?;
            Ok(socket)
        })
    };
    let client = socket("atld1", "10.1.0.2:0").await.unwrap();
    let (server, impostor) =
        (socket("atlp1", "10.7.0.2:9").await.unwrap(), socket("atlq1", "10.7.0.2:9").await.unwrap());
    state.grants.push(grant(5, UDP, "10.1.9.7:99", "10.7.0.2:9", &[v4]));
    apply(&state).unwrap();
    let mut buf = [0; 8];
    client.send_to(b"open", "10.1.9.7:99").unwrap();
    let (_, peer) = server.recv_from(&mut buf).unwrap();
    impostor.send_to(b"forged", peer).unwrap();
    assert!(client.recv_from(&mut buf).is_err(), "a datagram of another domain arrived: {buf:?}");
    server.send_to(b"real", peer).unwrap();
    assert_eq!(client.recv_from(&mut buf).unwrap(), (4, "10.1.9.7:99".parse().unwrap()));

    // Without the grant both directions of an open connection are cut.
    let listener = in_netns(&t.ns["atlp1"], || Ok(std::net::TcpListener::bind("[::]:81")?)).await.unwrap();
    for (addr, source, alias) in [("10.7.0.2:81", v4, "10.1.9.7:81"), ("[fd17::2]:81", v6, "[fd11::907]:81")] {
        state.grants.push(grant(5, TCP, alias, addr, &[source]));
        apply(&state).unwrap();
        let mut near = in_netns(&t.ns["atld1"], move || Ok(std::net::TcpStream::connect(alias)?)).await.unwrap();
        let (mut far, _) = listener.accept().unwrap();
        for stream in [&near, &far] {
            stream.set_read_timeout(Some(Duration::from_millis(700))).unwrap();
        }
        near.write_all(b"1").unwrap();
        assert_eq!(far.read(&mut buf).unwrap(), 1);
        // A change elsewhere keeps the connection.
        apply(&state).unwrap();
        far.write_all(b"2").unwrap();
        assert_eq!(near.read(&mut buf).unwrap(), 1);
        state.grants.pop();
        apply(&state).unwrap();
        near.write_all(b"3").unwrap();
        far.write_all(b"4").unwrap();
        assert!(far.read(&mut buf).is_err(), "{alias}: sent after the grant was removed");
        assert!(near.read(&mut buf).is_err(), "{alias}: answered after the grant was removed");
    }
    // Without any grant, too.
    client.send_to(b"open", "10.1.9.7:99").unwrap();
    server.recv_from(&mut buf).unwrap();
    state.grants.clear();
    apply(&state).unwrap();
    client.send_to(b"more", "10.1.9.7:99").unwrap();
    server.send_to(b"push", peer).unwrap();
    assert!(server.recv_from(&mut buf).is_err() && client.recv_from(&mut buf).is_err(), "a flow outlived its grant");
    t.check("atld1", "10.1.9.7:7", "").await;
    t.check("atlp1", "169.254.1.4:7", "").await;
    state.grants = granted;
    apply(&state).unwrap();
    t.check("atld1", "10.1.9.7:7", "atlp1").await;
}

/// The container's domain may be the Default one, or Private with the address of
/// a container in another domain, with and without egress.
#[tokio::test]
#[ignore = "needs root"]
async fn public_ports() {
    let (d, p, q) = (domain(1, 1, true), domain(100, 5, true), domain(200, 6, false));
    let [d, p, q] = [d, p, q].map(|d| Domain { public: true, ..d });
    let mut t = TestNode::new(&[d, p, q]).await;
    t.internet().await;
    for domain in [d, p, q] {
        t.node.endpoints.ensure_domain(domain).await.unwrap();
    }
    t.containers(&[
        ("atld1", d, "10.1.0.2", "fd11::2"),
        ("atld2", d, "10.1.0.3", "fd11::3"),
        ("atlp1", p, "10.7.0.2", "fd17::2"),
        ("atlq1", q, "10.7.0.2", "fd17::2"),
    ])
    .await;
    echo(&t.ns["atlp1"], "range", "[::]:1007").await;
    serve_tcp(&t.ns["atlq1"], 80).await;
    let mut state = State {
        zones: vec![zone(d), zone(p), zone(q)],
        default_zone: Some(1),
        addresses: ["192.0.2.1", "2001:db8::1"].map(|a| a.parse().unwrap()).into(),
        ..Default::default()
    };
    for (zone, addr) in [(1, "10.1.0.2"), (1, "fd11::2")] {
        state.public.push(public(zone, UDP, addr, 7..=7, 7));
    }
    for addr in ["10.7.0.2", "fd17::2"] {
        state.public.push(public(5, UDP, addr, 1000..=1999, 1000));
        state.public.push(public(5, UDP, addr, 5007..=5007, 7));
        state.public.push(public(6, UDP, addr, 6007..=6007, 7));
        state.public.push(public(6, TCP, addr, 80..=80, 80));
        state.public.push(public(6, TCP, addr, 8080..=8080, 80));
    }
    apply(&state).unwrap();

    let (v4, v6) = ("192.0.2.1", "[2001:db8::1]");
    for (from, to, want4, want6) in [
        ("inet", 7, "atld1 192.0.2.254:", "atld1 [2001:db8::fe]:"),
        ("inet", 1007, "range 192.0.2.254:", "range [2001:db8::fe]:"),
        ("inet", 5007, "atlp1 192.0.2.254:", "atlp1 [2001:db8::fe]:"),
        ("inet", 6007, "atlq1 192.0.2.254:", "atlq1 [2001:db8::fe]:"),
        ("inet", 1008, "", ""),
        ("inet", 2007, "", ""),
        // From this node like from another one, whatever the domain.
        ("atld2", 7, "atld1 192.0.2.1:", "atld1 [2001:db8::1]:"),
        ("atld1", 7, "atld1 192.0.2.1:", "atld1 [2001:db8::1]:"),
        ("atld2", 6007, "atlq1 192.0.2.1:", "atlq1 [2001:db8::1]:"),
        ("atlp1", 6007, "atlq1 192.0.2.1:", "atlq1 [2001:db8::1]:"),
        ("atlp1", 1007, "range 192.0.2.1:", "range [2001:db8::1]:"),
        ("atlq1", 7, "", ""), // no egress
    ] {
        t.check(from, &format!("{v4}:{to}"), want4).await;
        t.check(from, &format!("{v6}:{to}"), want6).await;
    }
    for (from, port, want) in
        [("inet", 80, true), ("inet", 8080, true), ("atlp1", 8080, true), ("inet", 7, false), ("atlq1", 80, false)]
    {
        for addr in [v4, v6] {
            assert_eq!(dial_tcp(&t.ns[from], &format!("{addr}:{port}")).await, want, "{from} -> {addr}:{port}");
        }
    }
    // Isolation is unchanged, and egress of the containers too.
    t.check("atld2", "10.7.0.2:7", "").await;
    t.check("atlq1", "10.1.0.2:7", "").await;
    t.check("atlq1", "198.51.100.1:7", "").await;
    t.check("atlp1", "198.51.100.1:7", "inet 192.0.2.1:").await;
    // One client port to equal container addresses and ports of two domains.
    for (port, want) in [(5007, "atlp1 "), (6007, "atlq1 ")] {
        for addr in [v4, v6] {
            let answer = t.ask_from("inet", 40000, &format!("{addr}:{port}")).await;
            assert!(answer.starts_with(want), "{addr}:{port}: {answer:?}");
        }
    }

    // Policies see the client's address and the container's port.
    let (node, client) = ("192.0.2.1", "192.0.2.254");
    let policy = |ingress: &[(&str, i32)], egress: &[(&str, i32)]| {
        let entries = |list: &[(&str, i32)], entry: &dyn Fn(&str, i32) -> v1::PolicyEntry| {
            list.iter().map(|(peer, port)| entry(peer, *port)).collect()
        };
        v1::PolicySet {
            ingress_restricted: strings(&["10.1.0.2"]),
            ingress_allow: entries(ingress, &|peer, port| entry(peer, "10.1.0.2", Some(UDP), port)),
            egress_restricted: strings(&["10.1.0.3"]),
            egress_allow: entries(egress, &|peer, port| entry("10.1.0.3", peer, Some(UDP), port)),
            ..Default::default()
        }
    };
    for (name, policy, inet, inside, to_private) in [
        ("nothing", policy(&[], &[]), false, false, false),
        ("the client", policy(&[(client, 7)], &[]), true, false, false),
        ("another port", policy(&[(client, 8)], &[]), false, false, false),
        ("the container's address", policy(&[("10.1.0.3", 7)], &[("10.1.0.2", 7)]), false, false, false),
        ("egress to the node", policy(&[(client, 7)], &[(node, 0)]), true, false, true),
        ("both", policy(&[(node, 7)], &[(node, 7)]), false, true, false),
    ] {
        let state = State { policy: Some(&policy), ..state.clone() };
        apply(&state).unwrap();
        for (from, port, want) in [("inet", 7, inet), ("atld2", 7, inside), ("atld2", 6007, to_private)] {
            let answer = t.ask_from(from, 0, &format!("{node}:{port}")).await;
            assert_eq!(!answer.is_empty(), want, "allowed {name}: {from} -> {port}: {answer:?}");
        }
    }
    apply(&state).unwrap();

    // An open connection survives a new table, an ended container ends it.
    let ask = async || t.ask_from("inet", 40001, "192.0.2.1:5007").await;
    assert!(ask().await.starts_with("atlp1 "));
    for port in &mut state.public {
        if port.ports == (5007..=5007) {
            port.zone = 6;
        }
    }
    apply(&state).unwrap();
    assert!(ask().await.starts_with("atlp1 "), "the flow moved with the table");
    let atlq1 = "10.7.0.2".parse().unwrap();
    end_others(&[(5, atlq1), (6, atlq1)].into()).unwrap();
    assert!(ask().await.starts_with("atlp1 "), "a connection to a container that is there ended");
    end_others(&[(6, atlq1)].into()).unwrap();
    assert!(ask().await.starts_with("atlq1 "), "the flow stayed at the old container");

    state.public.clear();
    apply(&state).unwrap();
    end_others(&HashSet::new()).unwrap();
    assert!(ask().await.is_empty());
    assert!(!run("nft list ruleset", "").contains("public"), "rules are left");
}

#[tokio::test]
#[ignore = "needs root"]
async fn backbone() {
    let mut t = TestNode::new(&[]).await;
    t.internet().await;
    echo(&t.node.path, "encap", "[::]:7472").await;
    echo(&t.node.path, "probe", "[::]:7474").await;

    apply(&State::default()).unwrap();
    t.check("inet", "192.0.2.1:7472", "").await;
    t.check("inet", "192.0.2.1:7474", "probe").await;
    t.check("inet", "[2001:db8::1]:7472", "").await;

    apply(&State { backbone: strings(&["atl-wg", "up0"]), ..Default::default() }).unwrap();
    t.check("inet", "192.0.2.1:7472", "encap").await;
    t.check("inet", "[2001:db8::1]:7472", "encap").await;
}

/// Containers reach the DNS server of their node and nothing else on it.
#[tokio::test]
#[ignore = "needs root"]
async fn node_ports() {
    let p = domain(100, 5, true);
    let mut t = TestNode::new(&[p]).await;
    t.containers(&[("atlp1", p, "10.0.0.2", "fd10::2")]).await;
    let addresses = run("ip -6 -o addr show dev atlp1 scope link", "");
    let link_local = addresses.split_whitespace().nth(3).unwrap().split('/').next().unwrap();
    for port in [53, 7441] {
        serve_tcp(&t.node.path, port).await;
    }
    let script = format!("exec 3<>/dev/tcp/{link_local}%eth0/7441 && head -c 2 <&3");
    let link_local_open = async || {
        let script = script.clone();
        let dial = move || Ok(Command::new("timeout").args(["2", "bash", "-c", &script]).output()?);
        in_netns(&t.ns["atlp1"], dial).await.unwrap().stdout == b"hi"
    };
    // Its address may still be checked for duplicates.
    let open = async { while !link_local_open().await {} };
    tokio::time::timeout(Duration::from_secs(20), open).await.expect("without the table everything is open");

    apply(&State { zones: vec![zone(p)], ..Default::default() }).unwrap();
    for node in ["169.254.1.53", "[fd00:a7e1::53]"] {
        for (port, open) in [(53, true), (7441, false)] {
            let to = format!("{node}:{port}");
            assert_eq!(dial_tcp(&t.ns["atlp1"], &to).await, open, "{to}");
        }
    }
    assert!(!link_local_open().await);
    // The node still reaches the container.
    for to in ["10.0.0.2:7", "[fd10::2]:7"] {
        assert!(ask_vrf("atl-vrf100", to).await.unwrap_or_default().starts_with("atlp1 "), "{to}");
    }
}

/// Thousands of elements fit one transaction.
#[tokio::test]
#[ignore = "needs root"]
async fn applies_large_states() {
    let _node = Node::new().await;
    let addr = |net: &str, i: usize| format!("{net}.{}.{}", i / 250, i % 250 + 1);
    let policy = v1::PolicySet {
        ingress_restricted: (0..5000).map(|i| addr("10.1", i)).collect(),
        ingress_allow: (0..5000).map(|i| entry(&addr("10.2", i), &addr("10.1", i), Some(TCP), 80)).collect(),
        ..Default::default()
    };
    let state = State {
        zones: (1..=500).map(|i| zone(domain(i, i as u16, true))).collect(),
        services: (0..1000)
            .map(|i| service(1, TCP, &format!("{}:80", addr("10.96", i)), &[&format!("{}:80", addr("10.1", i))]))
            .collect(),
        default_zone: Some(1),
        policy: Some(&policy),
        ..Default::default()
    };
    apply(&state).unwrap();
    // Replacing a table of this size, too.
    apply(&state).unwrap();
    for (set, want) in
        [("ingress4_restricted", 5000), ("ingress4_allow2", 5000), ("svc4", 1000), ("svc_addr4", 1000), ("egress", 500)]
    {
        let kind = if set == "svc4" { "map" } else { "set" };
        let listing = run(&format!("nft -n list {kind} inet atellar {set}"), "");
        let (_, elements) = listing.split_once("elements = {").unwrap();
        assert_eq!(elements.matches(',').count() + 1, want, "elements of {set}");
    }
}

/// A rejected transaction says what the kernel refused and changes nothing.
#[tokio::test]
#[ignore = "needs root"]
async fn rejected_transactions_change_nothing() {
    let _node = Node::new().await;
    apply(&State { zones: vec![zone(domain(1, 1, true))], ..Default::default() }).unwrap();
    let before = run("nft list ruleset", "");
    // The same VRF in two zones.
    let zones = vec![zone(domain(1, 1, true)), zone(domain(1, 2, true))];
    let error = apply(&State { zones, ..Default::default() }).unwrap_err();
    assert_eq!(format!("{error:#}"), "nftables: set vrf_zone, elements 1 to 2: EEXIST: File exists");
    assert_eq!(run("nft list ruleset", ""), before);
}

#[tokio::test]
#[ignore = "needs root"]
async fn deletes() {
    let _node = Node::new().await;
    delete().unwrap();
    apply(&State::default()).unwrap();
    assert_eq!(run("nft list tables", ""), "table inet atellar\n");
    delete().unwrap();
    delete().unwrap();
    assert_eq!(run("nft list tables", ""), "");
}
