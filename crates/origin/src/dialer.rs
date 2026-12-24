use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context as TaskContext, Poll, ready};
use std::time::Duration;

use anyhow::{Context, Result};
use atellar_pki::KeyPair;
use bytes::{Buf, Bytes};
use h2::client::{Connection, SendRequest};
use h2::{Reason, RecvStream, SendStream};
use http::{Request, StatusCode};
use rustls_pki_types::ServerName;
use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;

use crate::{
    CONNECTION_WINDOW, FRAME, HANDSHAKE_TIMEOUT, NAMESPACE_HEADER, PORT, Target, io_error, lost, poll_window, tune,
};

/// What a node may send on a stream before it is read: enough for 1 Gbit/s
/// over 30 ms.
const STREAM_WINDOW: u32 = 4 << 20;
/// Connections to nodes that no longer host backends are closed.
const IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Why a tunnel was not opened.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("target is not on the node")]
    NotLocal,
    #[error("container unreachable")]
    Unreachable,
    /// The node was not reached or refused the client.
    #[error(transparent)]
    Node(#[from] anyhow::Error),
}

type Pool = Arc<tokio::sync::Mutex<Vec<Arc<Link>>>>;

/// Opens tunnels to containers through the origin [`Server`](crate::Server) of
/// their node. Connections are shared by all streams to a node and made anew
/// when they break.
pub struct Dialer {
    tls: TlsConnector,
    nodes: Mutex<HashMap<IpAddr, Pool>>,
    port: u16,
}

impl Dialer {
    /// Authenticates with the ingress certificate in `key_pair` and trusts node
    /// certificates of the CA for the backbone IP dialed.
    pub fn new(key_pair: &KeyPair, ca_pem: &str) -> Result<Self> {
        let config = atellar_pki::client_config(ca_pem, Some(key_pair))?;
        Ok(Self { tls: Arc::new(config).into(), nodes: Mutex::default(), port: PORT })
    }

    #[cfg(test)]
    pub(crate) fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Opens a stream to `target` through the node with backbone IP `node`. It
    /// waits as long as the node and the container take; bound it with a
    /// timeout.
    pub async fn dial(&self, node: IpAddr, target: &Target) -> Result<Stream, Error> {
        loop {
            let (slot, reused) = self.slot(node).await?;
            match slot.open(target).await {
                Ok(stream) => return Ok(stream),
                // The connection broke or the node was closing it. No data was
                // sent, so the request can go to another one.
                Err(OpenError::Http2(e)) if reused && (!e.is_reset() || e.reason() == Some(Reason::REFUSED_STREAM)) => {
                    debug!(%node, "origin: connection lost: {e}");
                }
                Err(OpenError::Http2(e)) => return Err(anyhow::Error::from(e).into()),
                Err(OpenError::Status(StatusCode::FORBIDDEN)) => return Err(Error::NotLocal),
                Err(OpenError::Status(StatusCode::BAD_GATEWAY)) => return Err(Error::Unreachable),
                Err(OpenError::Status(status)) => return Err(anyhow::anyhow!("unexpected status {status}").into()),
            }
        }
    }

    /// Takes room for a stream on a connection to a node, on an existing one if
    /// possible; that is reported too. Concurrent calls share a new connection.
    async fn slot(&self, node: IpAddr) -> Result<(Slot, bool)> {
        let pool = self.nodes.lock().unwrap_or_else(PoisonError::into_inner).entry(node).or_default().clone();
        let mut links = pool.lock().await;
        links.retain(|l| l.is_open());
        if let Some(slot) = links.iter().find_map(Slot::take) {
            return Ok((slot, true));
        }
        let link = Arc::new(self.connect(node).await?);
        let slot = Slot::take(&link).context("connection closed")?;
        links.push(link);
        drop(links);
        drop(pool);
        // Forget nodes without connections.
        self.nodes.lock().unwrap_or_else(PoisonError::into_inner).retain(|_, pool| {
            Arc::strong_count(pool) > 1 || pool.try_lock().is_ok_and(|links| links.iter().any(|l| l.is_open()))
        });
        Ok((slot, false))
    }

    async fn connect(&self, node: IpAddr) -> Result<Link> {
        let addr = SocketAddr::new(node, self.port);
        let connect = async {
            let tcp = TcpStream::connect(addr).await?;
            tune(&tcp)?;
            self.tls.connect(ServerName::IpAddress(node.into()), tcp).await
        };
        let tls = timeout(HANDSHAKE_TIMEOUT, connect).await.map_err(io::Error::from).flatten();
        let tls = tls.with_context(|| format!("connect to {addr}"))?;
        let (requests, connection) = h2::client::Builder::new()
            .enable_push(false)
            .initial_window_size(STREAM_WINDOW)
            .initial_connection_window_size(CONNECTION_WINDOW)
            .max_frame_size(FRAME)
            .handshake(tls)
            .await?;
        let streams = watch::Sender::new(Some(0));
        let task = AbortOnDropHandle::new(tokio::spawn(drive(node, connection, streams.clone())));
        Ok(Link { requests, streams, _task: task })
    }
}

/// A connection to a node.
struct Link {
    requests: SendRequest<Bytes>,
    /// How many streams are open; `None` when no more can be opened.
    streams: watch::Sender<Option<usize>>,
    _task: AbortOnDropHandle<()>,
}

impl Link {
    fn is_open(&self) -> bool {
        self.streams.borrow().is_some()
    }
}

/// Moves the data of a connection until it breaks or was idle for a while.
async fn drive(
    node: IpAddr,
    mut connection: Connection<TlsStream<TcpStream>, Bytes>,
    streams: watch::Sender<Option<usize>>,
) {
    let ping = connection.ping_pong().expect("taken once");
    let result = tokio::select! {
        result = connection => result.map_err(anyhow::Error::from),
        () = lost(ping) => Err(anyhow::anyhow!("node does not answer")),
        () = idle(&streams) => Ok(()),
    };
    streams.send_replace(None);
    if let Err(e) = result {
        debug!(%node, "origin connection: {e:#}");
    }
}

/// Ends when there was no stream for [`IDLE_TIMEOUT`], with the connection
/// closed for new ones.
async fn idle(streams: &watch::Sender<Option<usize>>) {
    let mut changes = streams.subscribe();
    // Waiting cannot fail: `streams` is a sender.
    while changes.wait_for(|n| *n == Some(0)).await.is_ok() {
        let idle = timeout(IDLE_TIMEOUT, changes.changed()).await.is_err();
        if idle && streams.send_if_modified(|n| n.take_if(|n| *n == 0).is_some()) {
            return;
        }
    }
}

/// Room for one stream on a connection.
struct Slot(Arc<Link>);

enum OpenError {
    Http2(h2::Error),
    Status(StatusCode),
}

impl Slot {
    fn take(link: &Arc<Link>) -> Option<Self> {
        let max = link.requests.current_max_send_streams();
        let taken = link.streams.send_if_modified(|n| match n {
            Some(n) if *n < max => {
                *n += 1;
                true
            }
            _ => false,
        });
        taken.then(|| Self(link.clone()))
    }

    async fn open(self, target: &Target) -> Result<Stream, OpenError> {
        let request = Request::connect(target.addr.to_string())
            .header(NAMESPACE_HEADER, target.namespace_id)
            .body(())
            .expect("a socket address is an authority");
        let opened = async {
            let mut requests = self.0.requests.clone().ready().await?;
            let (response, send) = requests.send_request(request, false)?;
            Ok((response.await?, send))
        };
        match opened.await {
            Ok((response, send)) if response.status() == StatusCode::OK => {
                Ok(Stream { recv: response.into_body(), data: Bytes::new(), send, shut: false, _slot: self })
            }
            Ok((response, _)) => Err(OpenError::Status(response.status())),
            Err(e) => {
                let e: h2::Error = e;
                // Broken or being closed by the node; its open streams go on.
                if !e.is_reset() || e.reason() == Some(Reason::REFUSED_STREAM) {
                    self.0.streams.send_replace(None);
                }
                Err(OpenError::Http2(e))
            }
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.streams.send_modify(|n| *n = n.map(|n| n - 1));
    }
}

/// One tunnel. Shutting it down ends the client's side: the container reads
/// the end and its answer still arrives. The container closing its side ends
/// the whole stream: reads return the end and later writes fail. Dropping it
/// aborts both directions. Its buffered reads do not copy.
pub struct Stream {
    recv: RecvStream,
    /// Received and not read yet.
    data: Bytes,
    send: SendStream<Bytes>,
    shut: bool,
    _slot: Slot,
}

impl AsyncBufRead for Stream {
    fn poll_fill_buf(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<&[u8]>> {
        let this = self.get_mut();
        while this.data.is_empty() {
            match ready!(this.recv.poll_data(cx)) {
                Some(Ok(data)) => {
                    this.recv.flow_control().release_capacity(data.len()).map_err(io_error)?;
                    this.data = data;
                }
                // A server that needs no more input resets the stream without
                // an error after a complete response.
                Some(Err(e)) if e.reason() != Some(Reason::NO_ERROR) => return Poll::Ready(Err(io_error(e))),
                _ => break,
            }
        }
        Poll::Ready(Ok(&this.data))
    }

    fn consume(mut self: Pin<&mut Self>, n: usize) {
        self.data.advance(n);
    }
}

impl AsyncRead for Stream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let data = ready!(self.as_mut().poll_fill_buf(cx))?;
        let n = data.len().min(buf.remaining());
        buf.put_slice(&data[..n]);
        self.consume(n);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Stream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let n = ready!(poll_window(&mut self.send, buf.len(), cx))?;
        self.send.send_data(Bytes::copy_from_slice(&buf[..n]), false).map_err(io_error)?;
        Poll::Ready(Ok(n))
    }

    /// The connection sends by itself.
    fn poll_flush(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        if !self.shut {
            self.shut = true;
            self.send.send_data(Bytes::new(), true).map_err(io_error)?;
        }
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::{Instant, sleep};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn closes_idle_connections() {
        let streams = watch::Sender::new(Some(0));
        let started = Instant::now();
        let used = async {
            sleep(IDLE_TIMEOUT / 2).await;
            streams.send_replace(Some(1));
            sleep(2 * IDLE_TIMEOUT).await;
            streams.send_replace(Some(0));
        };
        tokio::join!(idle(&streams), used);
        assert_eq!(started.elapsed(), IDLE_TIMEOUT * 7 / 2);
        assert_eq!(*streams.borrow(), None);
    }
}
