use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use atellar_endpoint::Domain;
use atellar_endpoint::testing::{Node, in_netns};
use atellar_pki::testing::Pki;
use atellar_pki::{Identity, Kind};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_util::task::AbortOnDropHandle;

use crate::{Dialer, Error, Route, Server, Stream, Target};

const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

fn node_id() -> Identity {
    Identity::new(Kind::Node, "c1", "n1").with_sans(["127.0.0.1"])
}

fn ingress_id() -> Identity {
    Identity::new(Kind::Workload, "c2", "ingress")
}

/// A server on loopback behind a TCP proxy that counts and cuts connections.
struct Origin {
    port: u16,
    accepted: Arc<AtomicUsize>,
    cut: Arc<Notify>,
    _tasks: [AbortOnDropHandle<()>; 2],
}

impl Origin {
    async fn start(
        pki: &Pki,
        id: &Identity,
        lookup: impl Fn(&Target) -> Option<Route> + Send + Sync + 'static,
    ) -> Self {
        let server = Server::new(&pki.key_pair(id), pki.ca.pem(), lookup).unwrap();
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let behind = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { server.serve(listener).await });

        let front = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let port = front.local_addr().unwrap().port();
        let (accepted, cut) = (Arc::new(AtomicUsize::new(0)), Arc::new(Notify::new()));
        let proxy = tokio::spawn({
            let (accepted, cut) = (accepted.clone(), cut.clone());
            async move {
                let mut connections = JoinSet::new();
                while let Ok((mut client, _)) = front.accept().await {
                    accepted.fetch_add(1, Ordering::Relaxed);
                    let cut = cut.clone();
                    connections.spawn(async move {
                        let mut server = TcpStream::connect(behind).await.unwrap();
                        tokio::select! {
                            _ = copy_bidirectional(&mut client, &mut server) => {}
                            () = cut.notified() => {}
                        }
                    });
                }
            }
        });
        Self { port, accepted, cut, _tasks: [server, proxy].map(AbortOnDropHandle::new) }
    }

    fn dialer(&self, pki: &Pki, id: &Identity) -> Dialer {
        Dialer::new(&pki.key_pair(id), pki.ca.pem()).unwrap().with_port(self.port)
    }

    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::Relaxed)
    }
}

/// Reads each connection to its end, answers `prefix` and the data, and closes
/// it, until the test's runtime ends.
fn serve_backend(listener: TcpListener, prefix: &'static str) -> Target {
    let target = Target { namespace_id: 1, addr: listener.local_addr().unwrap() };
    tokio::spawn(async move {
        while let Ok((mut connection, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut data = prefix.as_bytes().to_vec();
                if connection.read_to_end(&mut data).await.is_ok() {
                    // A client that went away is that client's failure.
                    let _ = connection.write_all(&data).await;
                }
            });
        }
    });
    target
}

async fn start_backend() -> Target {
    serve_backend(TcpListener::bind("127.0.0.1:0").await.unwrap(), "got: ")
}

/// Sends `message`, closes the sending side and returns the answer.
async fn exchange(mut stream: Stream, message: &str) -> std::io::Result<String> {
    stream.write_all(message.as_bytes()).await?;
    stream.shutdown().await?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await?;
    Ok(answer)
}

fn host(_: &Target) -> Option<Route> {
    Some(Route::Host)
}

#[tokio::test]
async fn tunnels_to_the_target() {
    for (addr, namespace_id) in [("127.0.0.1:0", 7), ("[::1]:0", u32::MAX)] {
        let Ok(listener) = TcpListener::bind(addr).await else {
            eprintln!("skipped {addr}: this host has no such address");
            continue;
        };
        let target = Target { namespace_id, ..serve_backend(listener, "got: ") };
        let pki = Pki::default();
        let (seen, mut lookups) = tokio::sync::mpsc::unbounded_channel();
        let origin = Origin::start(&pki, &node_id(), move |t| {
            seen.send(*t).unwrap();
            Some(Route::Host)
        })
        .await;
        let stream = origin.dialer(&pki, &ingress_id()).dial(LOOPBACK, &target).await;
        assert!(stream.is_ok(), "{addr}: {:?}", stream.err());
        assert_eq!(lookups.recv().await, Some(target));
        // The stream outlives its dialer.
        assert_eq!(exchange(stream.unwrap(), "hello").await.unwrap(), "got: hello");
    }
}

#[tokio::test]
async fn dial_errors() {
    // Bound but not listening, so that no other test gets the port.
    let closed = TcpSocket::new_v4().unwrap();
    closed.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let closed_addr = closed.local_addr().unwrap();
    let target = Target { namespace_id: 1, addr: closed_addr };
    let pki = Pki::default();
    for (name, route, want) in [
        ("not on the node", None, "target is not on the node"),
        ("container down", Some(Route::Host), "container unreachable"),
    ] {
        let origin = Origin::start(&pki, &node_id(), move |_| route.clone()).await;
        let error = origin.dialer(&pki, &ingress_id()).dial(LOOPBACK, &target).await.err().unwrap();
        assert!(matches!(error, Error::NotLocal | Error::Unreachable), "{name}");
        assert_eq!(error.to_string(), want, "{name}");
    }
}

#[tokio::test]
async fn admits_only_the_ingress() {
    let backend = start_backend().await;
    for (name, client, node, open) in [
        ("ingress", ingress_id(), node_id(), true),
        ("node client", node_id(), node_id(), false),
        ("DNS workload", Identity::new(Kind::Workload, "c2", "dns"), node_id(), false),
        (
            "node certificate for another IP",
            ingress_id(),
            Identity::new(Kind::Node, "c1", "n2").with_sans(["10.0.0.2"]),
            false,
        ),
    ] {
        let pki = Pki::default();
        let lookups = Arc::new(AtomicUsize::new(0));
        let counter = lookups.clone();
        let origin = Origin::start(&pki, &node, move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
            Some(Route::Host)
        })
        .await;
        let stream = origin.dialer(&pki, &client).dial(LOOPBACK, &backend).await;
        assert_eq!(stream.is_ok(), open, "{name}: {:?}", stream.err());
        assert_eq!(lookups.load(Ordering::Relaxed), usize::from(open), "{name}");
    }
}

#[tokio::test]
async fn streams_share_a_connection() {
    let (pki, backend) = (Pki::default(), start_backend().await);
    let origin = Origin::start(&pki, &node_id(), host).await;
    let dialer = Arc::new(origin.dialer(&pki, &ingress_id()));
    let mut streams = JoinSet::new();
    for i in 0..50 {
        let dialer = dialer.clone();
        streams.spawn(async move {
            let stream = dialer.dial(LOOPBACK, &backend).await.unwrap();
            assert_eq!(exchange(stream, &i.to_string()).await.unwrap(), format!("got: {i}"));
        });
    }
    streams.join_all().await;
    assert_eq!(origin.accepted(), 1);
}

#[tokio::test]
async fn a_full_connection_gets_another() {
    let (pki, backend) = (Pki::default(), start_backend().await);
    let origin = Origin::start(&pki, &node_id(), host).await;
    let dialer = origin.dialer(&pki, &ingress_id());
    let mut streams = Vec::new();
    for _ in 0..300 {
        let stream = timeout(Duration::from_secs(10), dialer.dial(LOOPBACK, &backend)).await;
        streams.push(stream.expect("waits for a free stream").unwrap());
    }
    assert_eq!(origin.accepted(), 2);
    for stream in streams {
        assert_eq!(exchange(stream, "x").await.unwrap(), "got: x");
    }
}

#[tokio::test]
async fn dials_again_after_a_lost_connection() {
    let (pki, backend) = (Pki::default(), start_backend().await);
    let origin = Origin::start(&pki, &node_id(), host).await;
    let dialer = origin.dialer(&pki, &ingress_id());
    let mut stream = dialer.dial(LOOPBACK, &backend).await.unwrap();
    origin.cut.notify_waiters();
    assert!(stream.read_to_end(&mut Vec::new()).await.is_err(), "stream survived its connection");
    let stream = dialer.dial(LOOPBACK, &backend).await.unwrap();
    assert_eq!(exchange(stream, "again").await.unwrap(), "got: again");
    assert_eq!(origin.accepted(), 2);
}

/// Bulk data arrives complete at a slow reader, and a stream nobody reads does
/// not stop the others.
#[tokio::test]
async fn flow_control() {
    let data: Arc<[u8]> = (0..8 << 20).map(|i: u32| (i / 7) as u8).collect();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Target { namespace_id: 1, addr: listener.local_addr().unwrap() };
    tokio::spawn({
        let data = data.clone();
        async move {
            // Sends without reading first, then checks what the client sent.
            while let Ok((mut connection, _)) = listener.accept().await {
                let data = data.clone();
                tokio::spawn(async move {
                    // Fails for the client that never reads.
                    if connection.write_all(&data).await.is_ok() {
                        let mut got = Vec::new();
                        connection.read_to_end(&mut got).await.unwrap();
                        connection.write_all(if got == data[..] { b"same" } else { b"diff" }).await.unwrap();
                    }
                });
            }
        }
    });
    let pki = Pki::default();
    let origin = Origin::start(&pki, &node_id(), host).await;
    let dialer = origin.dialer(&pki, &ingress_id());
    let _unread = dialer.dial(LOOPBACK, &target).await.unwrap();
    let mut stream = dialer.dial(LOOPBACK, &target).await.unwrap();
    let mut got = vec![0; data.len()];
    for part in got.chunks_mut(4 << 20) {
        sleep(Duration::from_millis(20)).await;
        stream.read_exact(part).await.unwrap();
    }
    assert!(got == data[..]);
    stream.write_all(&data).await.unwrap();
    stream.shutdown().await.unwrap();
    let mut verdict = String::new();
    stream.read_to_string(&mut verdict).await.unwrap();
    assert_eq!(verdict, "same");
}

/// A client learns that an answer is incomplete, and a container that its
/// client is gone.
#[tokio::test]
async fn passes_aborts_on() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Target { namespace_id: 1, addr: listener.local_addr().unwrap() };
    let pki = Pki::default();
    let origin = Origin::start(&pki, &node_id(), host).await;
    let dialer = origin.dialer(&pki, &ingress_id());

    let (stream, accepted) = tokio::join!(dialer.dial(LOOPBACK, &target), listener.accept());
    let (mut stream, (mut container, _)) = (stream.unwrap(), accepted.unwrap());
    container.write_all(b"part").await.unwrap();
    assert_eq!(stream.read_u32().await.unwrap(), u32::from_be_bytes(*b"part"));
    container.set_zero_linger().unwrap();
    drop(container);
    assert!(stream.read_u8().await.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset));

    let (stream, accepted) = tokio::join!(dialer.dial(LOOPBACK, &target), listener.accept());
    let (mut container, _) = accepted.unwrap();
    drop(stream);
    let ended = timeout(Duration::from_secs(5), container.read_to_end(&mut Vec::new())).await;
    assert!(ended.is_ok(), "container connection outlives its client");
}

/// Two domains hold the same container address; each is reached through its
/// own VRF.
#[tokio::test]
#[ignore = "needs root"]
async fn dials_through_the_vrf() {
    let mut node = Node::new().await;
    let mut targets = Vec::new();
    for (domain, name, answer) in [(1, "atl1", "first: "), (2, "atl2", "second: ")] {
        node.endpoints
            .ensure_domain(Domain { id: domain, zone: domain as u16, egress: false, public: false })
            .await
            .unwrap();
        let (netns, _) = node.container(name, domain, "10.128.0.2", "fd00:a7e1:1::2").await;
        let listener = in_netns(&netns, || {
            let listener = std::net::TcpListener::bind("10.128.0.2:8080")?;
            listener.set_nonblocking(true)?;
            Ok(TcpListener::from_std(listener)?)
        });
        targets.push((Target { namespace_id: domain, ..serve_backend(listener.await.unwrap(), answer) }, answer));
    }
    let pki = Pki::default();
    let origin = Origin::start(&pki, &node_id(), |t| {
        Some(Route::Domain { vrf: atellar_endpoint::vrf_name(t.namespace_id), zone: t.namespace_id as u16 })
    })
    .await;
    let dialer = origin.dialer(&pki, &ingress_id());
    for (target, answer) in targets {
        let stream = dialer.dial(LOOPBACK, &target).await.unwrap();
        assert_eq!(exchange(stream, "hi").await.unwrap(), format!("{answer}hi"));
    }
    assert!(Route::Host.connect("10.128.0.2:8080".parse().unwrap()).await.is_err(), "reached without the VRF");
}
