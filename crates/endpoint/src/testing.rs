//! A test node: routing domains and containers in private network namespaces,
//! and sockets in them. Everything panics on failure and needs root.

use std::{
    fs,
    io::Read,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use nix::{
    sched::{CloneFlags, unshare},
    sys::socket::{setsockopt, sockopt::BindToDevice},
    unistd::gettid,
};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, UdpSocket},
    time::timeout,
};

pub use crate::netns::in_netns;
use crate::{Container, Endpoints, delete_netns, new_netns};

const TIMEOUT: Duration = Duration::from_millis(500);

/// The host network namespace of a test node. The namespaces it created are
/// removed when it is dropped.
pub struct Node {
    pub endpoints: Endpoints,
    /// Path of the node's namespace.
    pub path: PathBuf,
    id: String,
    netns: Vec<String>,
}

impl Node {
    /// Moves the calling thread into a fresh network namespace. The test needs
    /// a current-thread runtime, as `#[tokio::test]` creates by default.
    pub async fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        unshare(CloneFlags::CLONE_NEWNET).unwrap();
        // The strictest a host may have it; the namespace would inherit its value.
        for conf in ["all", "default"] {
            fs::write(format!("/proc/sys/net/ipv4/conf/{conf}/rp_filter"), "1").unwrap();
        }
        let endpoints = Endpoints::open().unwrap();
        let lo = endpoints.host.link("lo").await.unwrap().unwrap();
        endpoints.host.adjust_link(&lo, None, None, None).await.unwrap();
        Self {
            endpoints,
            path: format!("/proc/{}/task/{}/ns/net", process::id(), gettid()).into(),
            id: format!("atltest-{}-{}", process::id(), NEXT.fetch_add(1, Ordering::Relaxed)),
            netns: Vec::new(),
        }
    }

    /// Creates a network namespace.
    pub async fn netns(&mut self, name: &str) -> PathBuf {
        let name = format!("{}-{name}", self.id);
        let path = new_netns(&name).await.unwrap();
        self.netns.push(name);
        path
    }

    /// Creates a container with host veth `host_name` in an existing domain
    /// and returns its namespace and host ifindex.
    pub async fn container(&mut self, host_name: &str, domain: u32, ipv4: &str, ipv6: &str) -> (PathBuf, u32) {
        let netns = self.netns(host_name).await;
        let c = Container {
            host_name: host_name.into(),
            netns: netns.clone(),
            domain,
            ipv4: ipv4.parse().unwrap(),
            ipv6: ipv6.parse().unwrap(),
            own_stack: false,
        };
        (netns, self.endpoints.add_container(&c).await.unwrap())
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        for name in &self.netns {
            // A leftover namespace must not hide why the test failed.
            let _ = delete_netns(name);
        }
    }
}

async fn udp(ns: &Path, bind: SocketAddr) -> UdpSocket {
    in_netns(ns, move || {
        let socket = std::net::UdpSocket::bind(bind)?;
        socket.set_nonblocking(true)?;
        Ok(UdpSocket::from_std(socket)?)
    })
    .await
    .unwrap()
}

fn any(to: SocketAddr, port: u16) -> SocketAddr {
    let ip = if to.is_ipv4() { IpAddr::V4(Ipv4Addr::UNSPECIFIED) } else { Ipv6Addr::UNSPECIFIED.into() };
    (ip, port).into()
}

/// Answers UDP datagrams to `bind` in `ns` with "`name` source" until the
/// test's runtime ends. `[::]` also serves IPv4.
pub async fn echo(ns: &Path, name: &str, bind: &str) {
    let socket = udp(ns, bind.parse().unwrap()).await;
    let name = name.to_owned();
    tokio::spawn(async move {
        let mut buf = [0; 64];
        while let Ok((_, from)) = socket.recv_from(&mut buf).await {
            let source = SocketAddr::new(from.ip().to_canonical(), from.port());
            // An answer that cannot be sent is a missing answer to the test.
            let _ = socket.send_to(format!("{name} {source}").as_bytes(), from).await;
        }
    });
}

async fn exchange(socket: UdpSocket, to: SocketAddr) -> Option<(String, SocketAddr)> {
    socket.send_to(b"?", to).await.ok()?;
    let mut buf = [0; 64];
    let (n, from) = timeout(TIMEOUT, socket.recv_from(&mut buf)).await.ok()?.ok()?;
    Some((String::from_utf8_lossy(&buf[..n]).into(), from))
}

/// Sends a datagram from `ns`, from local port `port` (0: any), to `to` and
/// returns the answer and where it came from.
pub async fn ask(ns: &Path, port: u16, to: &str) -> Option<(String, SocketAddr)> {
    let to = to.parse().unwrap();
    exchange(udp(ns, any(to, port)).await, to).await
}

/// Sends a datagram from a socket of the calling thread's namespace bound to a
/// VRF device to `to` and returns the answer.
pub async fn ask_vrf(vrf: &str, to: &str) -> Option<String> {
    let to = to.parse().unwrap();
    let socket = UdpSocket::bind(any(to, 0)).await.unwrap();
    setsockopt(&socket, BindToDevice, &vrf.into()).unwrap();
    Some(exchange(socket, to).await?.0)
}

/// Accepts TCP connections to `port` in `ns` and writes "hi" on each until the
/// test's runtime ends.
pub async fn serve_tcp(ns: &Path, port: u16) {
    let listener = in_netns(ns, move || {
        let listener = std::net::TcpListener::bind((Ipv6Addr::UNSPECIFIED, port))?;
        listener.set_nonblocking(true)?;
        Ok(TcpListener::from_std(listener)?)
    })
    .await
    .unwrap();
    tokio::spawn(async move {
        while let Ok((mut connection, _)) = listener.accept().await {
            // A client that went away is that client's failure.
            let _ = connection.write_all(b"hi").await;
        }
    });
}

/// Reports whether a TCP connection from `ns` to `to` gets "hi".
pub async fn dial_tcp(ns: &Path, to: &str) -> bool {
    let to = to.parse().unwrap();
    let answer = in_netns(ns, move || {
        let mut connection = std::net::TcpStream::connect_timeout(&to, TIMEOUT)?;
        connection.set_read_timeout(Some(TIMEOUT))?;
        let mut buf = [0; 2];
        connection.read_exact(&mut buf)?;
        Ok(buf)
    });
    answer.await.is_ok_and(|a| a == *b"hi")
}
