//! Listeners of TCP routes.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, ensure};
use arc_swap::ArcSwap;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;

use crate::connections::{Tasks, accept};
use crate::metrics::Open;
use crate::proxy::Proxy;
use crate::table::{Route, Table};

const BUFFER: usize = 32 << 10;

/// The open listeners by port. Dropping one stops accepting on its port and
/// leaves its connections open.
#[derive(Default)]
pub struct Listeners(HashMap<u16, AbortOnDropHandle<()>>);

impl Listeners {
    /// Listens on the port of every TCP route and closes the listeners of
    /// removed routes. A port that cannot be opened is tried again next time.
    pub async fn sync(&mut self, table: &Arc<ArcSwap<Table>>, proxy: &Arc<Proxy>, tasks: &Tasks) {
        let current = table.load_full();
        self.0.retain(|port, _| current.tcp.contains_key(port));
        for &port in current.tcp.keys().filter(|p| !self.0.contains_key(p)).collect::<Vec<_>>() {
            let listener = match atellar_pki::listen(&format!(":{port}")).await {
                Ok(listener) => listener,
                Err(e) => {
                    tracing::warn!("ingress: {e:#}");
                    continue;
                }
            };
            let (table, proxy, tasks) = (table.clone(), proxy.clone(), tasks.clone());
            let serve = async move {
                accept(listener, &tasks, |tcp, client| {
                    let (route, proxy) = (table.load().tcp.get(&port).cloned(), proxy.clone());
                    async move {
                        if let Some(route) = route
                            && let Err(e) = forward(tcp, client, &route, &proxy, &[]).await
                        {
                            tracing::debug!(route = route.options.name, %client, "ingress: {e:#}");
                        }
                    }
                })
                .await
            };
            self.0.insert(port, AbortOnDropHandle::new(tokio::spawn(serve)));
        }
    }
}

/// Connects a client to a backend of the route, after a PROXY protocol header
/// when the route asks for one. `start` is what the client already sent.
pub async fn forward(tcp: TcpStream, client: SocketAddr, route: &Route, proxy: &Proxy, start: &[u8]) -> Result<()> {
    ensure!(route.options.allows(client.ip().to_canonical()), "the client is not allowed");
    let _open = Open::new(&route.options.stats);
    let mut error = anyhow!("no backend");
    for backend in route.candidates(None) {
        match proxy.dial(&backend).await {
            Ok(mut tunnel) => {
                if route.proxy_protocol {
                    tunnel.write_all(&proxy_header(client, tcp.local_addr()?)).await?;
                }
                tunnel.write_all(start).await?;
                return Ok(splice(tcp, tunnel, route.timeout).await?);
            }
            Err(e) => error = e,
        }
    }
    Err(error)
}

/// Copies both ways and passes the end of each direction on, until both ended,
/// one failed or neither had data for `idle`.
async fn splice(a: impl AsyncRead + AsyncWrite, b: impl AsyncRead + AsyncWrite, idle: Duration) -> io::Result<()> {
    let active = watch::Sender::new(());
    let (a, b) = (tokio::io::split(a), tokio::io::split(b));
    let mut seen = active.subscribe();
    tokio::select! {
        result = async { tokio::try_join!(copy(a.0, b.1, &active), copy(b.0, a.1, &active)) } => result.map(|_| ()),
        () = async { while timeout(idle, seen.changed()).await.is_ok() {} } => Ok(()),
    }
}

async fn copy(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    active: &watch::Sender<()>,
) -> io::Result<()> {
    let mut buf = vec![0; BUFFER];
    loop {
        let n = from.read(&mut buf).await?;
        if n == 0 {
            return to.shutdown().await;
        }
        active.send_replace(());
        to.write_all(&buf[..n]).await?;
    }
}

/// A PROXY protocol v2 header for a TCP connection. Mixed families are sent as
/// IPv6 with IPv4-mapped addresses.
fn proxy_header(source: SocketAddr, destination: SocketAddr) -> Vec<u8> {
    use std::net::IpAddr::{V4, V6};
    let mut header = b"\r\n\r\n\0\r\nQUIT\n\x21".to_vec();
    match (source.ip().to_canonical(), destination.ip().to_canonical()) {
        (V4(s), V4(d)) => {
            // TCP over IPv4, 12 bytes of addresses.
            header.extend([0x11, 0, 12]);
            header.extend([s.octets(), d.octets()].concat());
        }
        (s, d) => {
            let v6 = |ip| match ip {
                V4(ip) => ip.to_ipv6_mapped().octets(),
                V6(ip) => ip.octets(),
            };
            // TCP over IPv6, 36 bytes of addresses.
            header.extend([0x21, 0, 36]);
            header.extend([v6(s), v6(d)].concat());
        }
    }
    header.extend(source.port().to_be_bytes());
    header.extend(destination.port().to_be_bytes());
    header
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_proxy_headers() {
        let v4 = [203, 0, 113, 7, 198, 51, 100, 1, 0xc7, 0x38, 0x15, 0x38];
        let v6 = |tail: &[u8]| {
            let source = "2001:db8::1".parse::<std::net::Ipv6Addr>().unwrap().octets();
            [&source[..], tail].concat()
        };
        let second = "2001:db8::2".parse::<std::net::Ipv6Addr>().unwrap().octets();
        let mapped = "::ffff:192.0.2.1".parse::<std::net::Ipv6Addr>().unwrap().octets();
        for (desc, source, destination, family, addresses) in [
            ("ipv4", "203.0.113.7:51000", "198.51.100.1:5432", 0x11, v4.to_vec()),
            ("ipv4-mapped", "[::ffff:203.0.113.7]:51000", "198.51.100.1:5432", 0x11, v4.to_vec()),
            (
                "ipv6",
                "[2001:db8::1]:443",
                "[2001:db8::2]:8443",
                0x21,
                v6(&[&second[..], &[1, 0xbb, 0x20, 0xfb]].concat()),
            ),
            ("mixed", "[2001:db8::1]:1", "192.0.2.1:2", 0x21, v6(&[&mapped[..], &[0, 1, 0, 2]].concat())),
        ] {
            let mut want = vec![0x0d, 0x0a, 0x0d, 0x0a, 0, 0x0d, 0x0a, 0x51, 0x55, 0x49, 0x54, 0x0a, 0x21, family, 0];
            want.push(addresses.len() as u8);
            want.extend(addresses);
            assert_eq!(proxy_header(source.parse().unwrap(), destination.parse().unwrap()), want, "{desc}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn splice_ends() {
        let idle = Duration::from_secs(60);
        let start = tokio::time::Instant::now();
        let ((mut client, a), (b, mut backend)) = (tokio::io::duplex(8), tokio::io::duplex(8));
        let spliced = tokio::spawn(splice(a, b, idle));
        // Data in one direction keeps both open.
        for _ in 0..3 {
            tokio::time::sleep(idle / 2).await;
            client.write_all(b"0123456789").await.unwrap();
            backend.read_exact(&mut [0; 10]).await.unwrap();
        }
        // The end of one direction leaves the other open.
        client.shutdown().await.unwrap();
        assert_eq!(backend.read(&mut [0; 1]).await.unwrap(), 0);
        backend.write_all(b"bye").await.unwrap();
        client.read_exact(&mut [0; 3]).await.unwrap();
        // Without data both close.
        spliced.await.unwrap().unwrap();
        assert_eq!(start.elapsed(), idle / 2 * 3 + idle);
        assert_eq!(client.read(&mut [0; 1]).await.unwrap(), 0);
    }
}
