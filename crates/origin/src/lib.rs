//! The ingress tunnel between the edge (`atellar ingress`) and the nodes
//! running the backends. The [`Server`] runs in the agent on every node and
//! splices tunnel streams to local containers through their VRF; the
//! [`Dialer`] runs in the ingress and opens one [`Stream`] per client
//! connection, multiplexed over HTTP/2 connections to the node.
//!
//! A stream is an HTTP/2 CONNECT request over TLS 1.3 with mutual
//! authentication: `:authority` is the container address as `ip:port` (IPv6 in
//! brackets) and the `atellar-namespace` header holds the decimal namespace ID.
//! The server answers 200 and then carries the bytes, 403 when the target is
//! not a container on its node and 502 when the container cannot be dialed.
#![cfg(target_os = "linux")]

mod dialer;
mod server;
#[cfg(test)]
mod tests;

use std::io;
use std::net::SocketAddr;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use h2::{Ping, PingPong, SendStream};
use http::HeaderName;
use socket2::{SockRef, TcpKeepalive};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

pub use dialer::{Dialer, Error, Stream};
pub use server::{Route, Server};

/// Where the [`Server`] listens on the node's backbone IP.
pub const PORT: u16 = 7473;

const NAMESPACE_HEADER: HeaderName = HeaderName::from_static("atellar-namespace");

/// What one peer may send on a connection before the other reads it. Streams
/// have their own, much smaller windows; this one must not run out, or a
/// stream nobody reads would stall the others.
const CONNECTION_WINDOW: u32 = 1 << 30;
/// Bulk data travels in frames of this size.
const FRAME: u32 = 64 << 10;

/// The time a peer gets to connect or to authenticate itself.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// A container address in a namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Target {
    pub namespace_id: u32,
    pub addr: SocketAddr,
}

/// Ends when the peer of a connection is gone without closing it (node down,
/// backbone path lost).
async fn lost(mut ping: PingPong) {
    loop {
        sleep(Duration::from_secs(30)).await;
        let pong = timeout(Duration::from_secs(15), ping.ping(Ping::opaque())).await;
        if !matches!(pong, Ok(Ok(_))) {
            return;
        }
    }
}

/// Waits until the peer takes more data and returns how much of `len` bytes.
fn poll_window(stream: &mut SendStream<Bytes>, len: usize, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
    stream.reserve_capacity(len);
    while stream.capacity() == 0 {
        match ready!(stream.poll_capacity(cx)) {
            Some(result) => result.map_err(io_error)?,
            None => return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
        };
    }
    Poll::Ready(Ok(stream.capacity().min(len)))
}

fn io_error(e: h2::Error) -> io::Error {
    if e.is_io() {
        e.into_io().unwrap_or_else(|| io::ErrorKind::BrokenPipe.into())
    } else {
        io::Error::new(io::ErrorKind::ConnectionReset, e)
    }
}

/// Sends small writes at once and finds dead peers of idle connections.
fn tune(tcp: &TcpStream) -> io::Result<()> {
    tcp.set_nodelay(true)?;
    let every = Duration::from_secs(15);
    SockRef::from(tcp).set_tcp_keepalive(&TcpKeepalive::new().with_time(every).with_interval(every).with_retries(9))
}
