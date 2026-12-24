//! Nodes as network namespaces connected by veths:
//!
//! ```text
//! A ==pa/pb 10.0.0.0/24 (public)== B        direct WireGuard
//! A ==ua/ub 192.168.1.0/24 (underlay)== B   trusted underlay
//! C 192.168.10.2 --\
//!                   N (masquerade) 10.9.0.254 == 10.9.0.3 R (relay)
//! D 192.168.20.2 --/
//! ```
//!
//! C and D reach only R, both from the same NAT address.

use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{self, Command};
use std::time::Duration;

use atellar_endpoint::testing::in_netns;
use atellar_endpoint::{delete_netns, new_netns};
use futures::StreamExt;
use netlink_packet_wireguard::{WireguardAttribute, WireguardPeerAttribute, WireguardTimeSpec};
use rtnetlink::packet_route::link::{InfoData, InfoVeth};
use rtnetlink::{Handle, LinkUnspec, LinkVeth, RouteMessageBuilder};
use tokio::time::{sleep, timeout};
use tokio_util::task::AbortOnDropHandle;

use super::*;
use crate::socket::Socket;
use crate::wireguard::DevicePeer;

const TIMEOUT: Duration = Duration::from_secs(30);

/// A network namespace, removed when dropped.
struct Netns {
    name: String,
    path: PathBuf,
    rtnl: Handle,
    _connection: AbortOnDropHandle<()>,
}

impl Netns {
    async fn new(name: &str) -> Self {
        let name = format!("atlbb-{}-{name}", process::id());
        let path = new_netns(&name).await.unwrap();
        let (connection, rtnl, _) = in_netns(&path, || Ok(rtnetlink::new_connection()?)).await.unwrap();
        let connection = AbortOnDropHandle::new(tokio::spawn(connection));
        let ns = Self { name, path, rtnl, _connection: connection };
        ns.up("lo").await;
        ns
    }

    async fn index(&self, link: &str) -> u32 {
        let mut links = Box::pin(self.rtnl.link().get().match_name(link).execute());
        links.next().await.unwrap().unwrap().header.index
    }

    async fn up(&self, link: &str) {
        let link = LinkUnspec::new_with_index(self.index(link).await).up().build();
        self.rtnl.link().set(link).execute().await.unwrap();
    }

    async fn add_address(&self, link: &str, addr: &str) {
        let index = self.index(link).await;
        self.rtnl.address().add(index, addr.parse().unwrap(), 24).execute().await.unwrap();
    }

    /// Connects two namespaces with a veth: name and address (/24) of each end.
    async fn connect(&self, (name, addr): (&str, &str), other: &Self, (other_name, other_addr): (&str, &str)) {
        let netns = File::open(&other.path).unwrap();
        let peer = LinkUnspec::new_with_name(other_name).setns_by_fd(netns.as_raw_fd()).build();
        let veth = LinkVeth::new(name, other_name).set_info_data(InfoData::Veth(InfoVeth::Peer(peer))).build();
        self.rtnl.link().add(veth).execute().await.unwrap();
        for (ns, name, addr) in [(self, name, addr), (other, other_name, other_addr)] {
            ns.add_address(name, addr).await;
            ns.up(name).await;
        }
    }

    async fn default_route(&self, via: &str) {
        let route = RouteMessageBuilder::<Ipv4Addr>::new().gateway(via.parse().unwrap()).build();
        self.rtnl.route().add(route).execute().await.unwrap();
    }

    /// Runs `f` on a thread in the namespace, where it opens its sockets.
    async fn run<F: Future<Output: Send + 'static>>(&self, f: impl FnOnce() -> F + Send + 'static) -> F::Output {
        in_netns(&self.path, || Ok(tokio::runtime::Handle::current().block_on(f()))).await.unwrap()
    }
}

impl Drop for Netns {
    fn drop(&mut self) {
        // A leftover namespace must not hide why the test failed.
        let _ = delete_netns(&self.name);
    }
}

struct TestNode {
    ns: Netns,
    ip: Ipv4Addr,
    key: String,
    backbone: Backbone,
}

async fn open(ns: &Netns, ip: Ipv4Addr, key: &str) -> Backbone {
    let key: PrivateKey = key.parse().unwrap();
    ns.run(async move || Backbone::open(ip, &key).await).await.unwrap()
}

impl TestNode {
    async fn new(ns: Netns, ip: &str) -> Self {
        let (ip, key) = (ip.parse().unwrap(), PrivateKey::generate().to_base64());
        let backbone = open(&ns, ip, &key).await;
        Self { ns, ip, key, backbone }
    }

    /// Replaces the backbone like an agent restart.
    async fn restart(self) -> Self {
        // Drops the sockets, which hold their ports.
        drop(self.backbone);
        sleep(Duration::from_millis(50)).await;
        Self { backbone: open(&self.ns, self.ip, &self.key).await, ..self }
    }

    /// The node as a peer of another one.
    fn peer(&self, path: v1::PathType, endpoint: &str, keepalive: bool, candidates: &[&str]) -> v1::Peer {
        v1::Peer {
            node: self.ip.to_string(),
            backbone_ip: self.ip.to_string(),
            public_key: self.key.parse::<PrivateKey>().unwrap().public_key(),
            path_type: path.into(),
            endpoint: endpoint.into(),
            keepalive,
            candidates: candidates.iter().map(ToString::to_string).collect(),
            ..Default::default()
        }
    }

    async fn state(&self, peer: &Self) -> v1::PeerState {
        let health = self.backbone.health().await;
        health.into_iter().find(|s| s.node == peer.ip.to_string()).expect("no such peer")
    }

    async fn wait(&self, peer: &Self, up: bool) {
        let changed = async {
            while self.state(peer).await.up != up {
                sleep(Duration::from_millis(100)).await;
            }
        };
        timeout(TIMEOUT, changed).await.unwrap_or_else(|_| panic!("{} does not see {} up={up}", self.ip, peer.ip));
    }

    async fn device_peers(&self) -> Vec<DevicePeer> {
        self.backbone.wireguard.device().await.unwrap().peers
    }

    /// When the only peer completed its last handshake.
    async fn handshake(&self) -> WireguardTimeSpec {
        let mut peers = Vec::new();
        for attribute in self.backbone.wireguard.dump().await.unwrap() {
            if let WireguardAttribute::Peers(p) = attribute {
                peers.extend(p);
            }
        }
        assert_eq!(peers.len(), 1);
        let time = |a: &_| if let WireguardPeerAttribute::LastHandshake(time) = a { Some(*time) } else { None };
        let time = peers[0].iter().find_map(time).unwrap();
        assert_ne!(time, WireguardTimeSpec::default(), "no handshake");
        time
    }

    async fn routes(&self) -> Vec<Route> {
        routes::list(&self.backbone.rtnl).await.unwrap()
    }

    /// Sends a datagram like an encapsulated packet, on UDP 7472, and checks
    /// that it arrives from this node's backbone IP.
    async fn send(&self, to: &Self) {
        const PORT: u16 = 7472;
        let packet = b"\xa7\xe1\x01\x00encapsulated";
        let receiver = to.ns.run(async || Socket::bind(PORT).await.unwrap()).await;
        let sender = self.ns.run(async || Socket::bind(0).await.unwrap()).await;
        sender.send(packet, None, None, (to.ip, PORT).into()).await.unwrap();
        let mut buf = [0; 64];
        let got = timeout(Duration::from_secs(5), receiver.recv(&mut buf)).await.expect("no packet").unwrap();
        assert_eq!((&buf[..got.len], got.from.ip()), (&packet[..], self.ip.into()));
    }
}

#[tokio::test]
#[ignore = "needs root"]
async fn direct_and_underlay_paths() {
    let (ns_a, ns_b) = (Netns::new("a").await, Netns::new("b").await);
    ns_a.connect(("pa", "10.0.0.1"), &ns_b, ("pb", "10.0.0.2")).await;
    ns_a.connect(("ua", "192.168.1.1"), &ns_b, ("ub", "192.168.1.2")).await;
    let (mut a, b) = (TestNode::new(ns_a, "100.64.0.1").await, TestNode::new(ns_b, "100.64.0.2").await);

    // Devices.
    let device = a.backbone.wireguard.device().await.unwrap();
    assert_eq!(device.public_key, Some(a.key.parse::<PrivateKey>().unwrap().public()));
    assert_eq!(device.port, WIREGUARD_PORT);
    let link = a.backbone.rtnl.link(WIREGUARD_DEVICE).await.unwrap().unwrap();
    assert!(link.up && link.mtu == MTU, "{link:?}");
    let dummy = a.backbone.rtnl.link(BACKBONE_DEVICE).await.unwrap().unwrap();
    assert!(dummy.up);
    assert_eq!(a.backbone.rtnl.ipv4_addresses(dummy.index).await.unwrap(), [a.ip]);

    // Direct WireGuard.
    let direct = v1::PathType::WireguardDirect;
    let b_peer = b.peer(direct, "10.0.0.2:51820", false, &["192.168.1.2:7474"]);
    a.backbone.set_peers(std::slice::from_ref(&b_peer)).await.unwrap();
    b.backbone.set_peers(&[a.peer(direct, "10.0.0.1:51820", false, &["192.168.1.1:7474"])]).await.unwrap();
    a.wait(&b, true).await;
    timeout(TIMEOUT, async {
        while a.state(&b).await.reachable != ["192.168.1.2:7474"] {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    let state = a.state(&b).await;
    assert!(state.rtt_micros > 0 && state.observed_endpoint == "10.0.0.2:51820", "{state:?}");
    let node = Node { path: NodePath::WIREGUARD, ifindex: link.index };
    assert_eq!(a.backbone.nodes(), HashMap::from([(b.ip, node)]));
    let route = Route { to: b.ip, device: link.index, via: None, source: Some(a.ip) };
    assert_eq!(a.routes().await, [route]);
    a.send(&b).await;

    // Setting the same peers keeps sessions, across a restart too. Handshake
    // times are compared after another one would have a new time.
    let (handshake, peers) = (a.handshake().await, a.device_peers().await);
    sleep(Duration::from_millis(1100)).await;
    for _ in 0..3 {
        a.backbone.set_peers(std::slice::from_ref(&b_peer)).await.unwrap();
    }
    assert_eq!((a.handshake().await, a.device_peers().await), (handshake, peers.clone()));
    a = a.restart().await;
    assert_eq!(a.routes().await, [route]);
    a.backbone.set_peers(std::slice::from_ref(&b_peer)).await.unwrap();
    assert_eq!((a.handshake().await, a.device_peers().await), (handshake, peers));
    a.wait(&b, true).await;

    // Answers to probes leave from the probed address.
    a.ns.add_address("pa", "10.0.0.11").await;
    let probed: std::net::SocketAddr = "10.0.0.11:7474".parse().unwrap();
    let client = b.ns.run(async || Socket::bind(0).await.unwrap()).await;
    client.send(b"ATLPabcdefgh", None, None, probed).await.unwrap();
    let mut buf = [0; 64];
    let answer = timeout(Duration::from_secs(2), client.recv(&mut buf)).await.expect("no answer").unwrap();
    assert_eq!((&buf[..answer.len], answer.from), (&b"ATLPabcdefgh"[..], probed));

    // Underlay.
    let underlay = v1::PathType::Underlay;
    a.backbone.set_peers(&[b.peer(underlay, "192.168.1.2", false, &["192.168.1.2:7474"])]).await.unwrap();
    b.backbone.set_peers(&[a.peer(underlay, "192.168.1.1", false, &["192.168.1.1:7474"])]).await.unwrap();
    assert_eq!(a.device_peers().await, []);
    let ua = a.ns.index("ua").await;
    assert_eq!(a.backbone.nodes(), HashMap::from([(b.ip, Node { path: NodePath::UNDERLAY, ifindex: ua })]));
    let via = Some(Ipv4Addr::new(192, 168, 1, 2));
    assert_eq!(a.routes().await, [Route { to: b.ip, device: ua, via, source: Some(a.ip) }]);
    a.send(&b).await;
    a.wait(&b, true).await;

    // A next hop behind a router, next to a valid peer.
    a.ns.default_route("10.0.0.99").await;
    let other = v1::Peer { backbone_ip: "100.64.0.9".into(), ..b_peer };
    let result = a.backbone.set_peers(&[b.peer(underlay, "172.16.0.1", false, &[]), other]).await;
    assert!(result.is_err_and(|e| e.to_string().contains("not on a directly connected underlay")));
    assert_eq!(a.backbone.nodes().into_keys().collect::<Vec<_>>(), [Ipv4Addr::new(100, 64, 0, 9)]);
    assert_eq!(a.routes().await.len(), 1);

    // Removal: A has no route back to B any more, so B's probes go unanswered.
    a.backbone.set_peers(&[]).await.unwrap();
    assert!(a.routes().await.is_empty() && a.device_peers().await.is_empty());
    assert!(a.backbone.nodes().is_empty() && a.backbone.health().await.is_empty());
    b.wait(&a, false).await;

    // Another node identity replaces address and key.
    let ip = Ipv4Addr::new(100, 64, 0, 7);
    let key = PrivateKey::generate().to_base64();
    a = TestNode { ip, key, ..a }.restart().await;
    assert_eq!(a.backbone.rtnl.ipv4_addresses(dummy.index).await.unwrap(), [ip]);
    let public = a.backbone.wireguard.device().await.unwrap().public_key;
    assert_eq!(public, Some(a.key.parse::<PrivateKey>().unwrap().public()));
}

#[tokio::test]
#[ignore = "needs root"]
async fn relayed_path() {
    let (ns_c, ns_d) = (Netns::new("c").await, Netns::new("d").await);
    let (nat, ns_r) = (Netns::new("n").await, Netns::new("r").await);
    nat.connect(("nu", "10.9.0.254"), &ns_r, ("ru", "10.9.0.3")).await;
    ns_c.connect(("c0", "192.168.10.2"), &nat, ("nc", "192.168.10.1")).await;
    ns_d.connect(("d0", "192.168.20.2"), &nat, ("nd", "192.168.20.1")).await;
    ns_c.default_route("192.168.10.1").await;
    ns_d.default_route("192.168.20.1").await;
    nat.run(async || {
        fs::write("/proc/sys/net/ipv4/ip_forward", "1").unwrap();
        let rules = "table ip nat { chain post { type nat hook postrouting priority 100; oifname nu masquerade; }; }";
        assert!(Command::new("nft").arg(rules).status().unwrap().success());
    })
    .await;
    let c = TestNode::new(ns_c, "100.64.0.3").await;
    let d = TestNode::new(ns_d, "100.64.0.4").await;

    let session = |port, ip: &str| v1::RelaySession { port, a_ip: ip.into(), b_ip: ip.into(), ..Default::default() };
    // The session on this port first belongs to other nodes.
    let relays = ns_r
        .run(async move || {
            let mut relays = Relays::default();
            relays.set(&[session(51900, "10.9.0.1")]).await.unwrap();
            relays.set(&[session(51900, "10.9.0.254"), session(51901, "10.9.0.254")]).await.unwrap();
            relays
        })
        .await;
    let relay = v1::PathType::WireguardRelay;
    c.backbone.set_peers(&[d.peer(relay, "10.9.0.3:51900", true, &[])]).await.unwrap();
    d.backbone.set_peers(&[c.peer(relay, "10.9.0.3:51900", true, &[])]).await.unwrap();
    c.wait(&d, true).await;
    d.wait(&c, true).await;
    for (node, peer) in [(&c, &d), (&d, &c)] {
        let peers = node.device_peers().await;
        assert_eq!((peers[0].endpoint, peers[0].keepalive), ("10.9.0.3:51900".parse().ok(), 25));
        assert_eq!(node.state(peer).await.observed_endpoint, "", "relay endpoint reported");
    }
    c.send(&d).await;

    let mut relays = relays;
    relays.set(&[]).await.unwrap();
    c.wait(&d, false).await;
}
