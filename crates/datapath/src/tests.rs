//! Tests that run the programs with BPF_PROG_TEST_RUN or on real devices, in a
//! private network namespace and bpffs.

use std::{
    fs::{self, File},
    io::{ErrorKind, Read as _, Write as _},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    os::{
        fd::AsRawFd as _,
        unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    },
    path::Path,
    process::Command,
    thread::sleep,
    time::Duration,
};

use atellar_datapath_abi::{FlowKey, FlowState};
use aya::{
    TestRun as _, TestRunOptions,
    maps::{HashMap, Map, MapData},
    programs::{SchedClassifier, TcAttachType},
};
use nix::{
    libc,
    mount::{MntFlags, MsFlags, mount, umount2},
    net::if_::if_nametoindex,
    sched::{CloneFlags, unshare},
};
use tempfile::TempDir;
use tokio::{runtime::Runtime, time::timeout};

use crate::{
    Datapath, Endpoint, Endpoints, Flow, FlowKind, Flows, HOST_MAC, Namespace, Node, NodePath, Reason, Route, Service,
    attach, sys,
};

const OK: u32 = 0;
const SHOT: u32 = 2;
const REDIRECT: u32 = 7;
const LOOPBACK: u32 = 1;

const TCP: u8 = 6;
const UDP: u8 = 17;
const ICMPV6: u8 = 58;
const DSTOPTS: u8 = 60;
const IPV4: u16 = 0x0800;
const ARP: u16 = 0x0806;
const IPV6: u16 = 0x86dd;

const BACKBONE: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 1);
const MAC: [u8; 6] = [0x02, 0xa7, 10, 0, 0, 5];
const ZONE: u16 = 17;

/// A `struct __sk_buff`, the context of a test run.
type SkBuff = [u8; 192];
const MARK: usize = 8;
const GSO_SEGS: usize = 164;
const GSO_SIZE: usize = 176;

fn sk_buff(fields: &[(usize, u32)]) -> SkBuff {
    let mut ctx = [0; 192];
    for &(offset, value) in fields {
        ctx[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
    }
    ctx
}

struct Run {
    action: u32,
    packet: Vec<u8>,
    mark: u32,
}

/// A datapath in a fresh network namespace, which the test's thread enters, and
/// a fresh bpffs.
struct Testbed {
    d: Datapath,
    flows: Flows,
    runtime: Runtime,
    dir: TempDir,
}

impl Testbed {
    fn new() -> Self {
        unshare(CloneFlags::CLONE_NEWNET).unwrap();
        ip("link set lo up");
        // FIB lookups from an input interface need forwarding.
        fs::write("/proc/sys/net/ipv4/ip_forward", "1").unwrap();
        fs::write("/proc/sys/net/ipv6/conf/all/forwarding", "1").unwrap();
        let dir = tempfile::tempdir().unwrap();
        mount(Some("bpf"), dir.path(), Some("bpf"), MsFlags::empty(), None::<&str>).unwrap();
        let d = Datapath::open(dir.path(), BACKBONE).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let flows = runtime.block_on(async { d.flows() }).unwrap();
        Self { d, flows, runtime, dir }
    }

    fn run(&mut self, program: &str, packet: &[u8], ctx: &SkBuff) -> Run {
        let program: &mut SchedClassifier = self.d.program(program).unwrap();
        let mut out = vec![0; packet.len() + 256];
        let mut ctx_out = sk_buff(&[]);
        let result = program
            .test_run(TestRunOptions {
                data_in: Some(packet),
                data_out: Some(&mut out),
                ctx_in: Some(ctx),
                ctx_out: Some(&mut ctx_out),
                ..Default::default()
            })
            .unwrap();
        out.truncate(result.data_size_out as usize);
        let mark = u32::from_ne_bytes(ctx_out[MARK..MARK + 4].try_into().unwrap());
        Run { action: result.return_value, packet: out, mark }
    }

    fn run_container(&mut self, packet: &[u8]) -> Run {
        self.run("from_container", packet, &sk_buff(&[]))
    }

    fn try_next_flow(&mut self, wait: Duration) -> Option<Flow> {
        self.runtime.block_on(async { timeout(wait, self.flows.next()).await }).ok().map(Result::unwrap)
    }

    /// The next record of `kind`, skipping others.
    fn next_flow(&mut self, kind: FlowKind) -> Flow {
        loop {
            let flow = self.try_next_flow(Duration::from_secs(2)).unwrap_or_else(|| panic!("no record {kind:?}"));
            if flow.kind == kind {
                return flow;
            }
        }
    }

    fn set_endpoint(&mut self, bandwidth: u64) {
        self.d.set_endpoint(LOOPBACK, &endpoint(bandwidth)).unwrap();
    }

    fn set_namespace(&mut self) {
        self.d.set_namespace(7, Namespace { tx_ifindex: 99, zone: ZONE, stack: false }).unwrap();
    }

    /// Adds a backbone device with a WireGuard-style route to 100.64.0.2 and an
    /// underlay route to 100.64.0.3, and domain 5 on loopback.
    fn add_remotes(&mut self) {
        add_link("bb0", "type dummy");
        ip("addr add 192.168.1.1/24 dev bb0");
        ip("route add 100.64.0.2/32 dev bb0");
        ip("route add 100.64.0.3/32 via 192.168.1.3");
        self.d.set_domain(LOOPBACK, 5).unwrap();
        // 100.64.0.4 has no kernel route.
        for (node, path) in [
            ("100.64.0.2", NodePath::WIREGUARD),
            ("100.64.0.3", NodePath::UNDERLAY),
            ("100.64.0.4", NodePath::WIREGUARD),
        ] {
            self.d.set_node(node.parse().unwrap(), Node { path, ifindex: 0 }).unwrap();
        }
        for (prefix, node) in [
            ("10.1.0.0/24", "100.64.0.2"),
            ("fd00:1::/64", "100.64.0.2"),
            ("10.1.1.0/24", "100.64.0.3"),
            ("10.1.2.0/24", "100.64.0.4"),
            ("10.1.3.0/24", "100.64.0.9"), // unknown node
        ] {
            let route = Route { node: node.parse().unwrap(), namespace_id: 9 };
            self.d.set_route(5, prefix.parse().unwrap(), route).unwrap();
        }
    }
}

impl Drop for Testbed {
    fn drop(&mut self) {
        umount2(self.dir.path(), MntFlags::MNT_DETACH).unwrap();
    }
}

fn endpoint(bandwidth: u64) -> Endpoint {
    Endpoint {
        namespace_id: 7,
        ipv4: Ipv4Addr::new(10, 0, 0, 5),
        ipv6: "fd00::5".parse().unwrap(),
        mac: MAC,
        bandwidth,
    }
}

fn command(program: &str, args: &str) -> String {
    let output = Command::new(program).args(args.split_whitespace()).output().unwrap();
    assert!(output.status.success(), "{program} {args}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

fn ip(args: &str) {
    command("ip", args);
}

/// Adds a device, brings it up and returns its index.
fn add_link(name: &str, args: &str) -> u32 {
    ip(&format!("link add {name} {args}"));
    ip(&format!("link set {name} up"));
    if_nametoindex(name).unwrap()
}

fn egress_filters(dev: &str) -> usize {
    command("tc", &format!("filter show dev {dev} egress")).matches(" handle ").count()
}

// Packet builders. Checksums are only filled where something checks them.

fn ether(src: [u8; 6], proto: u16, payload: &[u8]) -> Vec<u8> {
    [&HOST_MAC[..], &src, &proto.to_be_bytes(), payload].concat()
}

fn ipv4(src: &str, dst: &str, proto: u8, payload: &[u8]) -> Vec<u8> {
    let [src, dst] = [src, dst].map(|a| a.parse::<Ipv4Addr>().unwrap().octets());
    let len = (20 + payload.len() as u16).to_be_bytes();
    let mut header = [&[0x45, 0], &len[..], &[0, 0, 0, 0, 64, proto, 0, 0], &src, &dst].concat();
    let sum = checksum(&header).to_be_bytes();
    header[10..12].copy_from_slice(&sum);
    [header, payload.to_vec()].concat()
}

fn ipv6(src: &str, dst: &str, next: u8, payload: &[u8]) -> Vec<u8> {
    let [src, dst] = [src, dst].map(|a| a.parse::<Ipv6Addr>().unwrap().octets());
    let len = (payload.len() as u16).to_be_bytes();
    [&[0x60, 0, 0, 0], &len[..], &[next, 64], &src, &dst, payload].concat()
}

fn udp(sport: u16, dport: u16, payload: &[u8]) -> Vec<u8> {
    let len = 8 + payload.len() as u16;
    [&sport.to_be_bytes()[..], &dport.to_be_bytes(), &len.to_be_bytes(), &[0, 0], payload].concat()
}

fn tcp(sport: u16, dport: u16, flags: u8, payload: &[u8]) -> Vec<u8> {
    [&sport.to_be_bytes()[..], &dport.to_be_bytes(), &[0; 8], &[5 << 4, flags, 0, 0, 0, 0, 0, 0], payload].concat()
}

/// An ICMPv6 message; neighbor messages carry a target address.
fn icmp6(kind: u8, target: Option<&str>) -> Vec<u8> {
    let mut message = vec![kind, 0, 0, 0, 0, 0, 0, 0];
    message.extend(target.iter().flat_map(|a| a.parse::<Ipv6Addr>().unwrap().octets()));
    message
}

fn arp(mac: [u8; 6], ip: &str) -> Vec<u8> {
    let ip = ip.parse::<Ipv4Addr>().unwrap().octets();
    [&[0, 1, 8, 0, 6, 4, 0, 1], &mac[..], &ip, &[0; 10]].concat()
}

fn checksum(b: &[u8]) -> u16 {
    let mut sum: u32 = b.chunks(2).map(|w| u32::from(w[0]) << 8 | u32::from(*w.get(1).unwrap_or(&0))).sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

/// What `to_remote` sends: outer headers from `src` plus an inner packet.
fn encap(src: &str, ns: u32, magic: u16, inner: &[u8]) -> Vec<u8> {
    let v6 = u8::from(inner[0] >> 4 == 6);
    let header = [&magic.to_be_bytes()[..], &[1, v6], &ns.to_be_bytes()].concat();
    ipv4(src, &BACKBONE.to_string(), UDP, &udp(40000, 7472, &[&header, inner].concat()))
}

/// Checks an encapsulated packet of namespace 9 without its Ethernet header.
fn check_encap(out: &[u8], inner: &[u8], node: &str) {
    let (ip, udp, header) = (&out[..20], &out[20..28], &out[28..36]);
    assert_eq!((ip[0], ip[6], ip[9]), (0x45, 0x40, UDP), "outer header {ip:x?}");
    assert_eq!(usize::from(be16(&ip[2..])), out.len());
    assert_eq!(checksum(ip), 0);
    assert_eq!(ip[12..16], BACKBONE.octets());
    assert_eq!(ip[16..20], node.parse::<Ipv4Addr>().unwrap().octets());
    assert!(be16(udp) >= 0x8000, "source port {}", be16(udp));
    assert_eq!(be16(&udp[2..]), 7472);
    assert_eq!(usize::from(be16(&udp[4..])), out.len() - 20);
    assert_eq!(be16(&udp[6..]), 0);
    assert_eq!(header, [0xa7, 0xe1, 1, u8::from(inner[0] >> 4 == 6), 0, 0, 0, 9]);
    assert_eq!(&out[36..], inner);
}

#[test]
#[ignore = "needs root"]
fn from_container() {
    let mut t = Testbed::new();
    t.set_endpoint(0);
    t.set_namespace();

    const LL: &str = "fe80::a7:aff:fe00:5"; // EUI-64 of MAC
    const OTHER: [u8; 6] = [0x02, 0xa7, 10, 0, 0, 6];
    let dns = udp(1000, 53, &[]);
    let syn = tcp(1000, 80, 0x02, &[]);
    let v4 = |src, l4: &[u8]| ipv4(src, "10.0.1.1", UDP, l4);
    let v6 = |src, next, l4: &[u8]| ipv6(src, "fd00::9", next, l4);
    // A destination options header in front of a router advertisement.
    let hidden = [&[ICMPV6, 0, 1, 4, 0, 0, 0, 0], &icmp6(134, None)[..]].concat();

    for (name, src, proto, payload, reason) in [
        ("ipv4", MAC, IPV4, v4("10.0.0.5", &dns), None),
        ("ipv4 wrong source", MAC, IPV4, v4("10.0.0.6", &dns), Some(Reason::SPOOF)),
        ("wrong mac", OTHER, IPV4, v4("10.0.0.5", &dns), Some(Reason::SPOOF)),
        ("dhcp server", MAC, IPV4, v4("10.0.0.5", &udp(67, 68, &[])), Some(Reason::DHCP)),
        ("ipv6", MAC, IPV6, v6("fd00::5", TCP, &syn), None),
        ("ipv6 wrong source", MAC, IPV6, v6("fd00::6", TCP, &syn), Some(Reason::SPOOF)),
        (
            "link-local neighbor solicitation",
            MAC,
            IPV6,
            ipv6(LL, "ff02::1:ff00:1", ICMPV6, &icmp6(135, Some("fe80::1"))),
            None,
        ),
        ("link-local udp", MAC, IPV6, ipv6(LL, "fe80::1", UDP, &dns), Some(Reason::SPOOF)),
        (
            "foreign link-local",
            MAC,
            IPV6,
            ipv6("fe80::1234", "ff02::1", ICMPV6, &icmp6(135, Some("fe80::1"))),
            Some(Reason::SPOOF),
        ),
        ("router advertisement", MAC, IPV6, ipv6(LL, "ff02::1", ICMPV6, &icmp6(134, None)), Some(Reason::NDP)),
        ("hidden router advertisement", MAC, IPV6, ipv6(LL, "ff02::1", DSTOPTS, &hidden), Some(Reason::NDP)),
        ("redirect", MAC, IPV6, v6("fd00::5", ICMPV6, &icmp6(137, Some("fd00::7"))), Some(Reason::NDP)),
        (
            "foreign neighbor advertisement",
            MAC,
            IPV6,
            v6("fd00::5", ICMPV6, &icmp6(136, Some("fd00::9"))),
            Some(Reason::NDP),
        ),
        ("own neighbor advertisement", MAC, IPV6, v6("fd00::5", ICMPV6, &icmp6(136, Some("fd00::5"))), None),
        ("dhcpv6 server", MAC, IPV6, v6("fd00::5", UDP, &udp(547, 546, &[])), Some(Reason::DHCP)),
        ("arp", MAC, ARP, arp(MAC, "10.0.0.5"), None),
        ("arp wrong address", MAC, ARP, arp(MAC, "10.0.0.6"), Some(Reason::SPOOF)),
        ("arp wrong mac", MAC, ARP, arp(OTHER, "10.0.0.5"), Some(Reason::SPOOF)),
        ("unknown ethertype", MAC, 0x88cc, vec![0; 46], Some(Reason::INVALID)),
    ] {
        let run = t.run_container(&ether(src, proto, &payload));
        match reason {
            Some(reason) => {
                assert_eq!(run.action, SHOT, "{name}");
                let flow = t.next_flow(FlowKind::DROP);
                assert_eq!((flow.reason, flow.namespace_id), (reason, 7), "{name}");
            }
            None => {
                assert_eq!(run.action, OK, "{name}");
                let zone = if proto == ARP { 0 } else { ZONE.into() };
                assert_eq!(run.mark, zone, "{name}");
            }
        }
    }
}

/// A 1000-byte packet of the test endpoint.
fn packet_1000() -> Vec<u8> {
    ether(MAC, IPV4, &ipv4("10.0.0.5", "10.0.1.1", UDP, &udp(1000, 53, &[0; 958])))
}

#[test]
#[ignore = "needs root"]
fn from_container_lookups() {
    let mut t = Testbed::new();
    assert_eq!(t.run_container(&packet_1000()).action, SHOT);
    assert_eq!(t.next_flow(FlowKind::DROP).reason, Reason::NO_ENDPOINT);
    t.set_endpoint(0);
    assert_eq!(t.run_container(&packet_1000()).action, SHOT);
    assert_eq!(t.next_flow(FlowKind::DROP).reason, Reason::NO_NAMESPACE);
}

#[test]
#[ignore = "needs root"]
fn bandwidth() {
    let mut t = Testbed::new();
    t.set_endpoint(1000); // the bucket floor of 128 KB applies
    t.set_namespace();
    let passed = (0..200).filter(|_| t.run_container(&packet_1000()).action == OK).count();
    // 1000-byte packets through a full 131072-byte bucket, plus at most a few
    // bytes of refill.
    assert_eq!(passed, 131);
    assert_eq!(t.next_flow(FlowKind::DROP).reason, Reason::BANDWIDTH);
}

#[test]
#[ignore = "needs root"]
fn flow_lifecycle() {
    let mut t = Testbed::new();
    t.set_endpoint(0);
    t.set_namespace();
    let send = |t: &mut Testbed, flags| {
        t.run_container(&ether(MAC, IPV4, &ipv4("10.0.0.5", "10.0.1.1", TCP, &tcp(4000, 443, flags, &[]))));
    };

    send(&mut t, 0x02); // SYN
    let start = t.next_flow(FlowKind::START);
    assert_eq!(start.src, "10.0.0.5:4000".parse().unwrap());
    assert_eq!(start.dst, "10.0.1.1:443".parse().unwrap());
    assert_eq!((start.proto, start.ifindex, start.namespace_id), (TCP, LOOPBACK, 7));
    assert!(start.time.elapsed().unwrap() < Duration::from_secs(10), "time {:?}", start.time);

    // Pretend the last report is a minute ago, before the boot if need be.
    let states = MapData::from_pin(t.dir.path().join("maps-v1/flow_states")).unwrap();
    let mut states = HashMap::<_, FlowKey, FlowState>::try_from(Map::from_map_data(states).unwrap()).unwrap();
    let (key, state) = states.iter().next().unwrap().unwrap();
    states.insert(&key, &FlowState { reported: state.start.wrapping_sub(60_000_000_000), ..state }, 0).unwrap();
    send(&mut t, 0x10); // ACK
    let update = t.next_flow(FlowKind::UPDATE);
    assert_eq!((update.packets, update.bytes, update.start), (2, 2 * 54, start.start));

    send(&mut t, 0x11); // FIN+ACK
    send(&mut t, 0x10); // trailing ACK
    let end = t.next_flow(FlowKind::END);
    assert_eq!((end.packets, end.bytes, end.start, end.src), (3, 3 * 54, start.start, start.src));
    assert_eq!(t.try_next_flow(Duration::from_millis(100)), None);
}

#[test]
#[ignore = "needs root"]
fn to_remote() {
    let mut t = Testbed::new();
    t.add_remotes();
    let hello = udp(1000, 53, b"hello");
    let v4 = |dst| ipv4("10.0.0.5", dst, UDP, &hello);
    for (name, inner, node) in [
        ("wireguard", v4("10.1.0.7"), Some("100.64.0.2")),
        ("ipv6 inner", ipv6("fd00::5", "fd00:1::7", UDP, &hello), Some("100.64.0.2")),
        ("underlay", ipv4("10.0.0.5", "10.1.1.7", TCP, &tcp(1000, 80, 0x02, &[])), Some("100.64.0.3")),
        ("no kernel route", v4("10.1.2.7"), None),
        ("unknown node", v4("10.1.3.7"), None),
        ("no remote route", v4("10.9.0.7"), None),
    ] {
        println!("{name}");
        let proto = if inner[0] >> 4 == 6 { IPV6 } else { IPV4 };
        let run = t.run("to_remote", &ether(HOST_MAC, proto, &inner), &sk_buff(&[]));
        match node {
            Some(node) => {
                assert_eq!(run.action, REDIRECT);
                assert_eq!(be16(&run.packet[12..]), IPV4);
                check_encap(&run.packet[14..], &inner, node);
            }
            None => {
                assert_eq!(run.action, SHOT);
                assert_eq!(t.next_flow(FlowKind::DROP).reason, Reason::NO_ROUTE);
            }
        }
    }
}

#[test]
#[ignore = "needs root"]
fn from_backbone() {
    let mut t = Testbed::new();
    // Private namespace 9: a VRF with atl-tx and a container veth.
    add_link("vrf9", "type vrf table 109");
    let tx_ifindex = add_link("atl-tx9", "master vrf9 type dummy");
    add_link("atl5", "master vrf9 type veth peer name atl5p");
    ip("route add 10.2.0.5/32 dev atl5 table 109");
    ip("route add fd00:2::5/128 dev atl5 table 109");
    t.d.set_namespace(9, Namespace { tx_ifindex, zone: 20, stack: false }).unwrap();
    // A Default namespace.
    t.d.set_namespace(3, Namespace { tx_ifindex: 77, zone: 21, stack: true }).unwrap();
    // Test runs arrive on interface 0; before kernel 5.12 it cannot be chosen.
    for (node, ifindex) in [("100.64.0.2", 0), ("100.64.0.3", 42)] {
        t.d.set_node(node.parse().unwrap(), Node { path: NodePath::UNDERLAY, ifindex }).unwrap();
    }

    /// The packet passed on, without its Ethernet header, and its mark; or the drop reason.
    type Outcome<'a> = Result<(&'a [u8], u32), Reason>;
    let hello = udp(1000, 53, b"hello");
    let in4 = ipv4("10.3.0.1", "10.2.0.5", UDP, &hello);
    let in6 = ipv6("fd00:3::1", "fd00:2::5", UDP, &hello);
    let lost = ipv4("10.3.0.1", "10.2.0.6", UDP, &hello);
    let foreign = ipv4("100.64.0.8", &BACKBONE.to_string(), UDP, &udp(1000, 51820, &[]));
    let cases: [(&str, Vec<u8>, u32, Outcome<'_>); 10] = [
        ("private", encap("100.64.0.2", 9, 0xa7e1, &in4), REDIRECT, Ok((&in4, 0))),
        ("private ipv6", encap("100.64.0.2", 9, 0xa7e1, &in6), REDIRECT, Ok((&in6, 0))),
        ("default stack", encap("100.64.0.2", 3, 0xa7e1, &in4), REDIRECT, Ok((&in4, 21))),
        ("default stack ipv6", encap("100.64.0.2", 3, 0xa7e1, &in6), REDIRECT, Ok((&in6, 21))),
        ("wrong interface", encap("100.64.0.3", 9, 0xa7e1, &in4), SHOT, Err(Reason::SPOOF)),
        ("unknown source", encap("100.64.0.8", 9, 0xa7e1, &in4), SHOT, Err(Reason::SPOOF)),
        ("bad magic", encap("100.64.0.2", 9, 0xbeef, &in4), SHOT, Err(Reason::INVALID)),
        ("unknown namespace", encap("100.64.0.2", 4, 0xa7e1, &in4), SHOT, Err(Reason::NO_NAMESPACE)),
        ("no route in vrf", encap("100.64.0.2", 9, 0xa7e1, &lost), SHOT, Err(Reason::NO_ROUTE)),
        ("not atellar", foreign.clone(), OK, Ok((&foreign, 0))),
    ];
    for (name, outer, action, want) in cases {
        let run = t.run("from_underlay", &ether(HOST_MAC, IPV4, &outer), &sk_buff(&[]));
        assert_eq!(run.action, action, "{name}");
        match want {
            Ok((inner, mark)) => {
                let proto = if inner[0] >> 4 == 6 { IPV6 } else { IPV4 };
                assert_eq!(run.packet[..6], HOST_MAC, "{name}");
                assert_eq!(be16(&run.packet[12..]), proto, "{name}");
                assert_eq!(&run.packet[14..], inner, "{name}");
                assert_eq!(run.mark, mark, "{name}");
            }
            Err(reason) => assert_eq!(t.next_flow(FlowKind::DROP).reason, reason, "{name}"),
        }
    }
}

/// BPF_PROG_TEST_RUN cannot build a real GSO packet: it sets gso_size but not
/// gso_type, and bpf_skb_adjust_room refuses GSO packets that are neither TCP
/// nor UDP_L4. Real GSO encapsulation is covered by the e2e suite.
#[test]
#[ignore = "needs root"]
fn gso() {
    let mut t = Testbed::new();
    t.add_remotes();
    let packet = ether(HOST_MAC, IPV4, &ipv4("10.0.0.5", "10.1.0.7", TCP, &tcp(1000, 80, 0x10, &[0; 2000])));
    let run = t.run("to_remote", &packet, &sk_buff(&[(GSO_SEGS, 2), (GSO_SIZE, 1000)]));
    assert_eq!(run.action, SHOT, "test runs encapsulate GSO packets now, assert the result instead");
    assert_eq!(t.next_flow(FlowKind::DROP).reason, Reason::INVALID);
}

/// Opens a TUN device, whose frames have no link-layer header, like WireGuard's.
fn tun(name: &str) -> File {
    let file = File::options().read(true).write(true).custom_flags(libc::O_NONBLOCK).open("/dev/net/tun").unwrap();
    // SAFETY: ifreq is plain data and outlives the ioctl.
    let result = unsafe {
        let mut request: libc::ifreq = std::mem::zeroed();
        for (to, from) in request.ifr_name.iter_mut().zip(name.bytes()) {
            *to = from as libc::c_char;
        }
        request.ifr_ifru.ifru_flags = (libc::IFF_TUN | libc::IFF_NO_PI) as libc::c_short;
        libc::ioctl(file.as_raw_fd(), libc::TUNSETIFF as _, &request)
    };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    ip(&format!("link set {name} up"));
    file
}

/// Sends and receives through attached programs, over the stack path of a
/// Default namespace.
#[test]
#[ignore = "needs root"]
fn real_devices() {
    const PEER: &str = "100.64.0.2";
    let mut t = Testbed::new();
    let mut wg = tun("wg0");
    let wg_ifindex = if_nametoindex("wg0").unwrap();
    ip("route add 100.64.0.2/32 dev wg0");
    let tx = add_link("atl-tx1", "address 02:a7:e1:00:00:01 type dummy");
    for args in ["10.2.0.5/24", "fd00:2::5/64 nodad"] {
        ip(&format!("addr add {args} dev atl-tx1"));
    }
    ip("route add 10.3.0.0/24 dev atl-tx1");
    ip("route add fd00:3::/64 dev atl-tx1");
    t.d.set_domain(tx, 1).unwrap();
    t.d.set_namespace(9, Namespace { tx_ifindex: tx, zone: 21, stack: true }).unwrap();
    t.d.set_node(PEER.parse().unwrap(), Node { path: NodePath::WIREGUARD, ifindex: wg_ifindex }).unwrap();
    t.d.attach_tx(tx).unwrap();
    t.d.attach_backbone(wg_ifindex).unwrap();

    for (local, peer) in [("10.2.0.5", "10.3.0.1"), ("fd00:2::5", "fd00:3::1")] {
        let route = Route { node: PEER.parse().unwrap(), namespace_id: 9 };
        t.d.set_route(1, peer.parse::<IpAddr>().unwrap().into(), route).unwrap();
        let [local, peer] = [local, peer].map(|a| SocketAddr::new(a.parse().unwrap(), 5000));
        let socket = UdpSocket::bind(local).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

        socket.send_to(b"ping", peer).unwrap();
        let sent = (0..200)
            .find_map(|_| {
                let mut packet = [0; 2048];
                match wg.read(&mut packet) {
                    // The kernel sends IPv6 multicast of its own.
                    Ok(n) if packet[0] == 0x45 => Some(packet[..n].to_vec()),
                    Ok(_) => None,
                    Err(e) => {
                        assert_eq!(e.kind(), ErrorKind::WouldBlock, "{e}");
                        sleep(Duration::from_millis(10));
                        None
                    }
                }
            })
            .expect("nothing sent to the peer");
        check_encap(&sent, &sent[36..], PEER);
        assert!(sent.ends_with(b"ping"));

        // The reply is the same packet with swapped addresses.
        let mut inner = sent[36..].to_vec();
        let (addrs, len, l4) = if local.is_ipv4() { (12, 4, 20) } else { (8, 16, 40) };
        inner[addrs..addrs + 2 * len].rotate_left(len);
        // The offloaded UDP checksum was never filled in.
        let pseudo = [&inner[addrs..addrs + 2 * len], &[0, UDP], &inner[l4 + 4..l4 + 6]].concat();
        inner[l4 + 6..l4 + 8].fill(0);
        let sum = checksum(&[&pseudo[..], &inner[l4..]].concat());
        inner[l4 + 6..l4 + 8].copy_from_slice(&sum.to_be_bytes());
        wg.write_all(&encap(PEER, 9, 0xa7e1, &inner)).unwrap();
        let mut buf = [0; 16];
        let (n, from) = socket.recv_from(&mut buf).unwrap();
        assert_eq!((&buf[..n], from), (&b"ping"[..], peer));
    }
}

#[test]
#[ignore = "needs root"]
fn socket_lb() {
    let mut t = Testbed::new();
    let own = fs::read_to_string("/proc/self/cgroup").unwrap();
    let own = own.lines().find_map(|line| line.strip_prefix("0::/")).unwrap();
    let cgroup = &Path::new("/sys/fs/cgroup").join(own);
    t.d.attach_cgroup(cgroup).unwrap();
    t.d.attach_cgroup(cgroup).unwrap(); // updates the pinned links
    t.d.set_cgroup_domain(fs::metadata(cgroup).unwrap().ino(), 5).unwrap();

    let timeout = Some(Duration::from_secs(1));
    for (proto, listen, service) in [
        (TCP, "127.0.0.1:0", "10.96.0.10:80"),
        (TCP, "[::1]:0", "[fd00:96::10]:80"),
        (UDP, "127.0.0.1:0", "10.96.0.10:53"),
        (UDP, "[::1]:0", "[fd00:96::10]:53"),
    ] {
        let addr: SocketAddr = service.parse().unwrap();
        let service = Service { domain_id: 5, proto, addr };
        let (backend, exchange): (_, Box<dyn Fn() -> SocketAddr>) = if proto == TCP {
            let server = TcpListener::bind(listen).unwrap();
            let exchange = move |server: &TcpListener| {
                let client = TcpStream::connect(addr).unwrap();
                server.accept().unwrap();
                client.peer_addr().unwrap() // getpeername
            };
            (server.local_addr().unwrap(), Box::new(move || exchange(&server)))
        } else {
            let server = UdpSocket::bind(listen).unwrap();
            server.set_read_timeout(timeout).unwrap();
            let exchange = move |server: &UdpSocket| {
                let client = UdpSocket::bind(listen).unwrap();
                client.set_read_timeout(timeout).unwrap();
                client.send_to(b"ping", addr).unwrap(); // sendmsg
                let mut buf = [0; 8];
                let (_, from) = server.recv_from(&mut buf).unwrap();
                server.send_to(b"pong", from).unwrap();
                client.recv_from(&mut buf).unwrap().1 // recvmsg
            };
            (server.local_addr().unwrap(), Box::new(move || exchange(&server)))
        };
        // The remote backend is never chosen while a local one exists.
        t.d.set_service(&service, &[backend], &[SocketAddr::new(backend.ip(), 1)]).unwrap();
        for _ in 0..5 {
            assert_eq!(exchange(), addr);
        }
    }
}

#[test]
#[ignore = "needs root"]
fn services() {
    let mut t = Testbed::new();
    let service = Service { domain_id: 5, proto: TCP, addr: "10.96.0.10:80".parse().unwrap() };
    let backends: Vec<SocketAddr> = (1..=3).map(|i| SocketAddr::from(([10, 0, 0, i], 8080))).collect();
    for (local, remote) in [(1, 2), (0, 1), (0, 0), (2, 1)] {
        let (local, remote) = (&backends[..local], &backends[3 - remote..]);
        t.d.set_service(&service, local, remote).unwrap();
        // Slot 0 and one slot per backend, no stale ones.
        assert_eq!(t.d.services.keys().count(), 1 + local.len() + remote.len());
    }
    assert!(t.d.set_service(&service, &["[fd00::1]:80".parse().unwrap()], &[]).is_err(), "mixed address families");
    assert!(t.d.set_service(&service, &vec![backends[0]; 0x10000], &[]).is_err(), "too many backends");
    t.d.delete_service(&service).unwrap();
    t.d.delete_service(&service).unwrap();
    assert_eq!(t.d.services.keys().count(), 0);
}

#[test]
#[ignore = "needs root"]
fn attach_and_sweep() {
    let mut t = Testbed::new();
    let ifindex = add_link("atl7", "type veth peer name atl7p");
    let pin = attach::tc_pin(&t.d.links, ifindex, TcAttachType::Ingress);
    // Before kernel 6.6 there is no TCX, and a clsact filter instead of a link.
    let tcx = SchedClassifier::query_tcx(ifindex, TcAttachType::Ingress).is_ok();
    let attached = || match SchedClassifier::query_tcx(ifindex, TcAttachType::Ingress) {
        Ok((_, programs)) => programs.iter().map(|p| p.name_as_str().unwrap().to_owned()).collect(),
        Err(_) => command("tc", "filter show dev atl7 ingress")
            .lines()
            .filter_map(|line| line.split(" handle 0x1 ").nth(1)?.split_whitespace().next().map(str::to_owned))
            .collect::<Vec<_>>(),
    };
    let link_id = || sys::link_info(&sys::open_pinned(&pin, 0).unwrap()).unwrap().id;

    t.d.attach_container(ifindex).unwrap();
    assert_eq!(attached(), ["from_container"]);
    let id = tcx.then(link_id);
    t.d.attach_container(ifindex).unwrap(); // updates the pinned link
    t.d.attach_backbone(ifindex).unwrap(); // swaps the program of the same hook
    assert_eq!(attached(), ["from_underlay"]);
    assert_eq!(tcx.then(link_id), id);
    t.d.detach(ifindex).unwrap();
    assert!(attached().is_empty());
    t.d.detach(ifindex).unwrap();
    assert!(t.d.attach_backbone(9999).is_err());

    // A deleted interface leaves a defunct pinned link that open removes.
    t.d.attach_container(ifindex).unwrap();
    assert_eq!(pin.exists(), tcx);
    ip("link del atl7");
    Datapath::open(t.dir.path(), BACKBONE).unwrap();
    assert!(!pin.exists());
    t.d.detach(ifindex).unwrap();
}

#[test]
#[ignore = "needs root"]
fn clsact() {
    let mut t = Testbed::new();
    let ifindex = add_link("atl-tx1", "type dummy");
    let program = t.d.program("to_remote").unwrap();
    for _ in 0..2 {
        attach::attach_clsact(program, ifindex, TcAttachType::Egress).unwrap(); // the second one replaces
        assert_eq!(egress_filters("atl-tx1"), 1);
    }
    attach::detach_clsact(ifindex).unwrap();
    assert_eq!(egress_filters("atl-tx1"), 0);
}

#[test]
#[ignore = "needs root"]
fn reopen() {
    let mut t = Testbed::new();
    let old = t.dir.path().join("maps-v0");
    fs::create_dir(&old).unwrap();
    let want = endpoint(1 << 20);
    t.d.set_endpoint(12, &want).unwrap();

    Datapath::open(t.dir.path(), BACKBONE).unwrap();
    assert!(!old.exists());

    let mut endpoints = Endpoints::open(t.dir.path()).unwrap();
    assert_eq!(endpoints.lookup(12).unwrap(), Some(want));
    assert_eq!(endpoints.lookup(13).unwrap(), None);
    assert!(endpoints.0.insert(&13, &Default::default(), 0).is_err(), "endpoints map is writable");
}
