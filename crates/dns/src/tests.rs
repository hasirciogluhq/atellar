use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use atellar_api::{resource, v1};
use atellar_datapath::{Datapath, Endpoint, Endpoints};
use atellar_endpoint::testing::{Node, in_netns};
use atellar_endpoint::{Domain, mac};
use hickory_proto::op::{Edns, Message, OpCode, Query, ResponseCode};
use hickory_proto::rr::{Name, RData, Record, RecordType};
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use tokio::net::TcpListener;
use tokio_util::task::AbortOnDropHandle;

use crate::records::{Asker, Records};
use crate::resolver::{Resolver, Transport, read_message, write_message};
use crate::server::{MAX_QUERIES, Server, Shares};
use crate::socket::Sockets;
use crate::upstreams;

/// Default namespaces.
const A: u32 = 10;
const B: u32 = 11;
/// Private namespaces.
const P1: u32 = 20;
const P2: u32 = 21;

/// A container of a namespace, `None` for ID 0. No grant names its address.
fn asker(namespace: u32) -> Option<Asker> {
    (namespace != 0).then_some(Asker { namespace, address: "192.0.2.99".parse().unwrap() })
}

/// Namespaces a, b (Default), p1, p2 (Private) with a record "web" each, plus
/// records "API" in a and "empty" in b.
fn records() -> Records {
    let ns = |name: &str, id, network_type: v1::NetworkType| {
        let meta = v1::Meta { name: name.into(), ..Default::default() };
        let network_type = network_type.into();
        resource(v1::Namespace { meta: meta.into(), namespace_id: id, network_type, ..Default::default() })
    };
    let record = |id, name: &str, ipv4: &[&str], ipv6: &[&str]| {
        let list = |l: &[&str]| l.iter().map(|a| a.to_string()).collect();
        let (ipv4, ipv6) = (list(ipv4), list(ipv6));
        resource(v1::DNSRecord { namespace_id: id, name: name.into(), ipv4, ipv6, ..Default::default() })
    };
    let items = [
        ns("a", A, v1::NetworkType::Default),
        ns("b", B, v1::NetworkType::Default),
        ns("p1", P1, v1::NetworkType::Private),
        ns("p2", P2, v1::NetworkType::Private),
        record(A, "web", &["192.0.2.10"], &["2001:db8::10"]),
        record(B, "web", &["192.0.2.11"], &["2001:db8::11"]),
        record(P1, "web", &["192.0.2.20"], &["2001:db8::20"]),
        record(P2, "web", &["192.0.2.21"], &["2001:db8::21"]),
        record(A, "API", &["192.0.2.12", "", "192.0.2.13"], &[""]),
        record(B, "empty", &[], &[]),
    ];
    Records::new(items.iter())
}

fn resolver(upstreams: Vec<SocketAddr>, records: Option<Records>) -> Resolver {
    let domain = Name::from_ascii("atellar.internal.").unwrap();
    Resolver { domain, upstreams, records: ArcSwapOption::new(records.map(Arc::new)) }
}

fn query(name: &str, ty: RecordType) -> Message {
    let mut query = Message::query();
    query.metadata.recursion_desired = true;
    query.add_query(Query::query(Name::from_ascii(name).unwrap(), ty));
    query
}

fn addresses(message: &Message) -> Vec<String> {
    let address = |r: &Record| match &r.data {
        RData::A(a) => a.0.to_string(),
        RData::AAAA(a) => a.0.to_string(),
        data => panic!("{data:?}"),
    };
    message.answers.iter().map(address).collect()
}

#[test]
fn lookup() {
    let records = records();
    for (desc, from, name, want) in [
        ("same namespace", A, "web", Some(&["192.0.2.10"][..])),
        ("same name, other namespace", B, "web", Some(&["192.0.2.11"])),
        ("private namespaces with the same name", P1, "web", Some(&["192.0.2.20"])),
        ("private namespaces with the same name", P2, "web", Some(&["192.0.2.21"])),
        ("empty addresses skipped", A, "api", Some(&["192.0.2.12", "192.0.2.13"])),
        ("name without addresses", B, "empty", Some(&[])),
        ("unknown name", A, "db", None),
        ("name of another namespace", A, "empty", None),
        ("domain itself", P1, "", Some(&[])),
        ("Default to Default", A, "web.b", Some(&["192.0.2.11"])),
        ("own namespace by name", A, "web.a", Some(&["192.0.2.10"])),
        ("own Private namespace by name", P1, "web.p1", Some(&["192.0.2.20"])),
        ("Default to Private", A, "web.p1", None),
        ("Private to Default", P1, "web.a", None),
        ("Private to Private", P1, "web.p2", None),
        ("unknown namespace", A, "web.c", None),
        ("unknown name in Default namespace", A, "db.b", None),
        ("visible namespace exists", A, "b", Some(&[])),
        ("invisible namespace", P1, "a", None),
        ("too many labels", A, "x.web.b", None),
        ("asker namespace unknown to the index", 99, "web.a", None),
    ] {
        let labels: Vec<_> = name.split('.').filter(|l| !l.is_empty()).collect();
        let got = records.lookup(asker(from).unwrap(), &labels).map(|a| &a.ipv4[..]);
        let want = want.map(|w| w.iter().map(|a| a.parse().unwrap()).collect::<Vec<Ipv4Addr>>());
        assert_eq!(got, want.as_deref(), "{desc}: {from} {name}");
    }
    assert!(records.lookup(asker(A).unwrap(), &["api"]).unwrap().ipv6.is_empty());
    assert_eq!(
        records.lookup(asker(A).unwrap(), &["web"]).unwrap().ipv6,
        ["2001:db8::10".parse::<Ipv6Addr>().unwrap()]
    );
}

/// Names of a Private namespace exist only for the containers a grant names.
#[test]
fn granted_names() {
    let ns = |name: &str, id, network_type: v1::NetworkType| {
        let meta = v1::Meta { name: name.into(), ..Default::default() }.into();
        resource(v1::Namespace { meta, namespace_id: id, network_type: network_type.into(), ..Default::default() })
    };
    let record = |name: &str, ipv4: &str, sources: &[&str]| {
        let sources = sources.iter().map(|s| s.to_string()).collect();
        let (name, ipv4) = (name.into(), vec![ipv4.into()]);
        resource(v1::DNSRecord { namespace_id: P1, name, ipv4, sources, ..Default::default() })
    };
    let records = Records::new(
        [
            ns("a", A, v1::NetworkType::Default),
            ns("p1", P1, v1::NetworkType::Private),
            ns("p2", P2, v1::NetworkType::Private),
            record("web", "10.7.0.2", &[]),
            record("db", "10.7.0.3", &[]),
            record("web", "10.96.0.1", &["10.1.0.2", "fd00::2"]),
        ]
        .iter(),
    );
    for (namespace, address, name, want) in [
        (A, "10.1.0.2", "web.p1", Some(Some("10.96.0.1"))),
        (A, "fd00::2", "web.p1", Some(Some("10.96.0.1"))),
        (A, "10.1.0.2", "p1", Some(None)),
        (A, "10.1.0.2", "db.p1", None),
        (A, "10.1.0.2", "p2", None),
        (A, "10.1.0.3", "web.p1", None),
        (A, "10.1.0.3", "p1", None),
        // The namespace itself sees its own addresses, whatever theirs are.
        (P1, "10.1.0.2", "web.p1", Some(Some("10.7.0.2"))),
        (P2, "10.1.0.2", "web.p1", None),
    ] {
        let asker = Asker { namespace, address: address.parse().unwrap() };
        let labels: Vec<_> = name.split('.').collect();
        let got = records.lookup(asker, &labels).map(|a| a.ipv4.first().map(|a| a.to_string()));
        assert_eq!(got, want.map(|w| w.map(str::to_owned)), "{namespace} {address} {name}");
    }
}

/// A resolver on 127.0.0.1 that answers every query with 198.51.100.1 over
/// UDP, after an answer to another query, and with 198.51.100.2 over TCP.
async fn upstream() -> (SocketAddr, [AbortOnDropHandle<()>; 2]) {
    fn answer(query: &[u8], address: [u8; 4]) -> Message {
        let mut answer = Message::from_vec(query).unwrap().into_response();
        let name = answer.queries[0].name().clone();
        answer.add_answer(Record::from_rdata(name, 60, RData::A(Ipv4Addr::from(address).into())));
        answer
    }
    let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = udp.local_addr().unwrap();
    let tcp = TcpListener::bind(addr).await.unwrap();
    let serve_udp = async move {
        let mut buf = [0; 512];
        loop {
            let (n, from) = udp.recv_from(&mut buf).await.unwrap();
            let right = answer(&buf[..n], [198, 51, 100, 1]);
            let mut wrong = right.clone();
            wrong.metadata.id ^= 1;
            for message in [wrong, right] {
                udp.send_to(&message.to_vec().unwrap(), from).await.unwrap();
            }
        }
    };
    let serve_tcp = async move {
        loop {
            let (mut connection, _) = tcp.accept().await.unwrap();
            let query = read_message(&mut connection).await.unwrap();
            let answer = answer(&query, [198, 51, 100, 2]).to_vec().unwrap();
            write_message(&mut connection, &answer).await.unwrap();
        }
    };
    (addr, [tokio::spawn(serve_udp), tokio::spawn(serve_tcp)].map(AbortOnDropHandle::new))
}

#[tokio::test]
async fn resolve() {
    use RecordType::{A as V4, AAAA as V6, MX};
    use ResponseCode::{NXDomain, NoError, Refused, ServFail};
    use Transport::{Tcp, Udp};
    let (up, _tasks) = upstream().await;
    let closed = "127.0.0.1:1".parse().unwrap();
    let synced = &resolver(vec![up], Some(records()));
    let unsynced = &resolver(vec![up], None);
    let down = &resolver(vec![closed], Some(records()));
    let failover = &resolver(vec![closed, up], Some(records()));
    for (desc, resolver, from, name, ty, transport, code, want) in [
        ("A same namespace", synced, A, "web.atellar.internal.", V4, Udp, NoError, &["192.0.2.10"][..]),
        ("AAAA same namespace", synced, A, "web.atellar.internal.", V6, Udp, NoError, &["2001:db8::10"]),
        ("case insensitive", synced, B, "WEB.Atellar.INTERNAL.", V4, Udp, NoError, &["192.0.2.11"]),
        ("Private namespaces apart", synced, P2, "web.atellar.internal.", V4, Tcp, NoError, &["192.0.2.21"]),
        ("Default to Default", synced, A, "web.b.atellar.internal.", V6, Udp, NoError, &["2001:db8::11"]),
        ("Default to Private", synced, A, "web.p1.atellar.internal.", V4, Udp, NXDomain, &[]),
        ("Private to Default", synced, P1, "web.a.atellar.internal.", V4, Udp, NXDomain, &[]),
        ("NODATA other type", synced, A, "web.atellar.internal.", MX, Udp, NoError, &[]),
        ("NODATA no addresses", synced, B, "empty.atellar.internal.", V4, Udp, NoError, &[]),
        ("domain itself", synced, A, "atellar.internal.", V4, Udp, NoError, &[]),
        ("unknown name", synced, A, "db.atellar.internal.", V4, Udp, NXDomain, &[]),
        ("wildcard label", synced, A, "*.web.atellar.internal.", V4, Udp, NXDomain, &[]),
        ("unknown asker in cluster domain", synced, 0, "web.atellar.internal.", V4, Udp, Refused, &[]),
        ("not synced yet", unsynced, A, "web.atellar.internal.", V4, Udp, ServFail, &[]),
        ("forwarded over UDP", synced, A, "example.com.", V4, Udp, NoError, &["198.51.100.1"]),
        ("forwarded over TCP", synced, P1, "example.com.", V4, Tcp, NoError, &["198.51.100.2"]),
        ("forwarded for unknown asker", synced, 0, "example.com.", V4, Udp, NoError, &["198.51.100.1"]),
        ("similar domain forwarded", synced, A, "xatellar.internal.", V4, Udp, NoError, &["198.51.100.1"]),
        ("parent domain forwarded", synced, A, "internal.", V4, Udp, NoError, &["198.51.100.1"]),
        ("upstream down", down, A, "example.com.", V4, Udp, ServFail, &[]),
        ("next upstream", failover, A, "example.com.", V4, Tcp, NoError, &["198.51.100.2"]),
        ("cluster names without upstream", down, A, "web.atellar.internal.", V4, Udp, NoError, &["192.0.2.10"]),
    ] {
        let query = query(name, ty);
        let answer = resolver.resolve(&query.to_vec().unwrap(), asker(from), transport).await.unwrap();
        let answer = Message::from_vec(&answer).unwrap();
        assert_eq!(answer.metadata.response_code, code, "{desc}");
        assert_eq!(addresses(&answer), want, "{desc}");
        assert_eq!((answer.metadata.id, &answer.queries), (query.metadata.id, &query.queries), "{desc}");
        assert!(answer.answers.iter().all(|r| r.name.to_ascii() == name), "{desc}: {answer:?}");
    }
}

#[tokio::test]
async fn odd_messages() {
    let resolver = resolver(Vec::new(), Some(records()));
    let mut update = query("web.atellar.internal.", RecordType::A);
    update.metadata.op_code = OpCode::Update;
    let mut two = query("web.atellar.internal.", RecordType::A);
    two.add_query(two.queries[0].clone());
    let answer = query("web.atellar.internal.", RecordType::A).into_response();
    for (desc, message, want) in [
        ("not a query", update.to_vec().unwrap(), Some(ResponseCode::NotImp)),
        ("two questions", two.to_vec().unwrap(), Some(ResponseCode::FormErr)),
        ("no question", Message::query().to_vec().unwrap(), Some(ResponseCode::FormErr)),
        ("an answer", answer.to_vec().unwrap(), None),
        ("garbage", vec![1; 5], None),
    ] {
        let got = resolver.resolve(&message, asker(A), Transport::Udp).await;
        assert_eq!(got.map(|m| Message::from_vec(&m).unwrap().metadata.response_code), want, "{desc}");
    }
}

/// A container that floods the server leaves room for the others.
#[test]
fn shares() {
    let shares = Shares::default();
    let mut flood: Vec<_> = (0..2 * MAX_QUERIES).filter_map(|_| shares.take(1)).collect();
    assert_eq!(flood.len(), MAX_QUERIES);
    assert!(shares.take(2).is_some());
    flood.pop();
    assert!(shares.take(1).is_some());
}

#[tokio::test]
async fn truncates_to_what_the_client_accepts() {
    let meta = v1::Meta { name: "a".into(), ..Default::default() };
    let network_type = v1::NetworkType::Default.into();
    let ns = resource(v1::Namespace { meta: meta.into(), namespace_id: A, network_type, ..Default::default() });
    let (ipv4, ipv6) = (0..100).map(|i| (format!("10.0.0.{i}"), format!("fd00::{i}"))).unzip();
    let big = resource(v1::DNSRecord { namespace_id: A, name: "big".into(), ipv4, ipv6, ..Default::default() });
    let resolver = resolver(Vec::new(), Some(Records::new([ns, big].iter())));
    for (ty, transport, edns, max, fit) in [
        // 12 bytes of header, 26 of question, 11 of EDNS, 16 or 28 per answer.
        (RecordType::A, Transport::Udp, None, 512, 29),
        (RecordType::AAAA, Transport::Udp, None, 512, 16),
        (RecordType::A, Transport::Udp, Some(100), 512, 28),
        (RecordType::A, Transport::Udp, Some(1232), 1232, 73),
        (RecordType::A, Transport::Udp, Some(4096), 4096, 100),
        (RecordType::AAAA, Transport::Tcp, None, 65535, 100),
    ] {
        let mut query = query("big.atellar.internal.", ty);
        if let Some(size) = edns {
            let mut edns = Edns::new();
            edns.set_max_payload(size);
            query.set_edns(edns);
        }
        let bytes = resolver.resolve(&query.to_vec().unwrap(), asker(A), transport).await.unwrap();
        let answer = Message::from_vec(&bytes).unwrap();
        assert!(bytes.len() <= max, "{ty} {edns:?}: {}", bytes.len());
        assert_eq!((answer.answers.len(), answer.metadata.truncation), (fit, fit < 100), "{ty} {transport:?} {edns:?}");
        assert_eq!(answer.edns.is_some(), edns.is_some());
        assert!(answer.metadata.authoritative && answer.metadata.recursion_desired);
        assert!(answer.answers.iter().all(|r| r.ttl == 5));
    }
}

#[test]
fn reads_upstreams() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, content: &str| {
        let path = dir.path().join(name);
        fs::write(&path, content).unwrap();
        path
    };
    let resolved = write("resolved", "nameserver 192.0.2.1\nnameserver 2001:db8::1\n");
    let stub = write("stub", "# nameserver 192.0.2.9\nnameserver 127.0.0.53 \nnameserver\nsearch example.com\n");
    let cluster = write("cluster", "nameserver 169.254.1.53\nnameserver fd00:a7e1::53\n");
    let zone = write("zone", "nameserver fe80::1%lo\nnameserver fe80::2%7\nnameserver fe80::3%nope\n");
    let missing = dir.path().join("missing");
    for (desc, paths, want) in [
        ("first existing file wins", vec![&resolved, &stub], Some(&["192.0.2.1:53", "[2001:db8::1]:53"][..])),
        ("missing file skipped", vec![&missing, &stub], Some(&["127.0.0.53:53"])),
        ("own addresses skipped", vec![&cluster], None),
        ("link-local with a zone", vec![&zone], Some(&["[fe80::1%1]:53", "[fe80::2%7]:53"])),
        ("no file", vec![&missing], None),
    ] {
        let got = upstreams(&paths).ok();
        let want = want.map(|w| w.iter().map(|a| a.parse().unwrap()).collect::<Vec<SocketAddr>>());
        assert_eq!(got, want, "{desc}");
    }
}

/// Unmounts a bpffs with the maps pinned in it.
struct BpfFs(tempfile::TempDir);

impl BpfFs {
    fn mount() -> Self {
        let dir = tempfile::tempdir().unwrap();
        mount(Some("bpf"), dir.path(), Some("bpf"), MsFlags::empty(), None::<&str>).unwrap();
        Self(dir)
    }
}

impl Drop for BpfFs {
    fn drop(&mut self) {
        umount2(self.0.path(), MntFlags::MNT_DETACH).unwrap();
    }
}

/// Asks like a container's resolver, blocking.
fn ask(server: SocketAddr, transport: Transport, query: &[u8]) -> std::io::Result<Vec<u8>> {
    let timeout = Some(Duration::from_secs(5));
    match transport {
        Transport::Udp => {
            let any: SocketAddr = if server.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }.parse().unwrap();
            let socket = UdpSocket::bind(any)?;
            socket.set_read_timeout(timeout)?;
            // Only answers from the address asked arrive.
            socket.connect(server)?;
            socket.send(query)?;
            let mut buf = vec![0; 512];
            let n = socket.recv(&mut buf)?;
            buf.truncate(n);
            Ok(buf)
        }
        Transport::Tcp => {
            let mut connection = TcpStream::connect_timeout(&server, Duration::from_secs(5))?;
            connection.set_read_timeout(timeout)?;
            connection.write_all(&(query.len() as u16).to_be_bytes())?;
            connection.write_all(query)?;
            let mut length = [0; 2];
            connection.read_exact(&mut length)?;
            let mut answer = vec![0; u16::from_be_bytes(length).into()];
            connection.read_exact(&mut answer)?;
            Ok(answer)
        }
    }
}

/// Runs the server on a node with a VRF for the Default domain with containers
/// of namespaces a and b, and one for each of the Private namespaces p1 and p2,
/// whose containers have the same addresses.
#[tokio::test]
#[ignore = "needs root"]
async fn identifies_containers_behind_vrfs() {
    use RecordType::{A as V4, AAAA as V6};
    use ResponseCode::{NXDomain, NoError, Refused};
    let mut node = Node::new().await;
    let bpffs = BpfFs::mount();
    let mut datapath = Datapath::open(bpffs.0.path(), Ipv4Addr::new(100, 64, 0, 1)).unwrap();
    for (zone, id) in (1..).zip([1, P1, P2]) {
        node.endpoints.ensure_domain(Domain { id, zone, egress: false, public: false }).await.unwrap();
    }
    let mut containers: Vec<(&str, PathBuf)> = Vec::new();
    for (name, domain, namespace_id, ipv4, ipv6) in [
        ("a", 1, Some(A), "10.0.0.2", "fd00:10::2"),
        ("b", 1, Some(B), "10.0.0.3", "fd00:10::3"),
        ("p1", P1, Some(P1), "10.1.0.2", "fd00:20::2"),
        ("p2", P2, Some(P2), "10.1.0.2", "fd00:20::2"),
        ("unregistered", 1, None, "10.0.0.4", "fd00:10::4"),
        ("spoofed", 1, Some(A), "10.0.0.5", "fd00:10::5"),
    ] {
        let (netns, ifindex) = node.container(&format!("atl{name}"), domain, ipv4, ipv6).await;
        if let Some(namespace_id) = namespace_id {
            let (mut ipv4, mut ipv6): (Ipv4Addr, Ipv6Addr) = (ipv4.parse().unwrap(), ipv6.parse().unwrap());
            if name == "spoofed" {
                // Its queries come from addresses that are not its own.
                (ipv4, ipv6) = ("10.0.0.99".parse().unwrap(), "fd00:10::99".parse().unwrap());
            }
            let endpoint = Endpoint { namespace_id, ipv4, ipv6, mac: mac(ipv4), bandwidth: 0 };
            datapath.set_endpoint(ifindex, &endpoint).unwrap();
        }
        containers.push((name, netns));
    }
    let resolver = Arc::new(resolver(Vec::new(), Some(records())));
    let server = Server { resolver, endpoints: Endpoints::open(bpffs.0.path()).unwrap() };
    let sockets = Sockets::open().unwrap();
    let _server = AbortOnDropHandle::new(tokio::spawn(server.serve(sockets)));
    for (from, name, ty, code, want) in [
        ("a", "web.atellar.internal.", V4, NoError, Some("192.0.2.10")),
        ("a", "web.atellar.internal.", V6, NoError, Some("2001:db8::10")),
        ("b", "web.atellar.internal.", V4, NoError, Some("192.0.2.11")),
        ("p1", "web.atellar.internal.", V4, NoError, Some("192.0.2.20")),
        ("p2", "web.atellar.internal.", V4, NoError, Some("192.0.2.21")),
        ("p2", "web.atellar.internal.", V6, NoError, Some("2001:db8::21")),
        ("a", "web.b.atellar.internal.", V4, NoError, Some("192.0.2.11")),
        ("p1", "web.a.atellar.internal.", V4, NXDomain, None),
        ("unregistered", "web.atellar.internal.", V4, Refused, None),
        ("spoofed", "web.atellar.internal.", V4, Refused, None),
    ] {
        let netns = &containers.iter().find(|(name, _)| *name == from).unwrap().1;
        for transport in [Transport::Udp, Transport::Tcp] {
            for server in ["169.254.1.53:53", "[fd00:a7e1::53]:53"] {
                let query = query(name, ty).to_vec().unwrap();
                let server = server.parse().unwrap();
                let answer = in_netns(netns, move || Ok(ask(server, transport, &query)?)).await;
                let answer = answer.unwrap_or_else(|e| panic!("{from} {transport:?} {server} {name}: {e:#}"));
                let answer = Message::from_vec(&answer).unwrap();
                assert_eq!(answer.metadata.response_code, code, "{from} {transport:?} {server} {name}");
                assert_eq!(addresses(&answer), Vec::from_iter(want), "{from} {transport:?} {server} {name}");
            }
        }
    }
}
