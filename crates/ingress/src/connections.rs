//! Client connections: accepting them, how long they may idle, and how they
//! end when the ingress stops.

use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use http::{Request, Response};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use hyper_util::server::conn::auto;
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::{sleep, timeout};
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;

use crate::http::Body;
use crate::metrics::{Open, Stats};

/// The time a client gets for the TLS handshake and for its first request.
pub const FIRST_REQUEST: Duration = Duration::from_secs(10);
/// How long a connection stays open without requests.
const IDLE: Duration = Duration::from_secs(2 * 60);
/// The time requests get to finish on shutdown, and a client to take note of a
/// closing connection.
const DRAIN: Duration = Duration::from_secs(5);

const KEEPALIVE: Duration = Duration::from_secs(15);
/// The wait after an accept error, such as too many open files.
const ERROR_PAUSE: Duration = Duration::from_millis(100);

const MAX_STREAMS: u32 = 250;
/// Enough for the largest cookies browsers send.
const MAX_HEADERS: u32 = 128 << 10;

/// The tasks of client connections.
#[derive(Clone, Default)]
pub struct Tasks {
    tracker: TaskTracker,
    /// Asks connections to end after their current requests.
    closing: CancellationToken,
    /// Ends every task.
    cut: CancellationToken,
}

impl Tasks {
    /// Ends every task when dropped.
    pub fn guard(&self) -> DropGuard {
        self.cut.clone().drop_guard()
    }

    pub fn spawn<F: Future<Output: Send> + Send + 'static>(&self, task: F) {
        self.tracker.spawn(self.cut.clone().run_until_cancelled_owned(task));
    }

    /// Spawns a task that shutting down does not wait for.
    pub fn spawn_background<F: Future<Output: Send> + Send + 'static>(&self, task: F) {
        tokio::spawn(self.cut.clone().run_until_cancelled_owned(task));
    }

    /// Lets current requests and streams finish for a few seconds.
    pub async fn drain(&self) {
        self.closing.cancel();
        self.tracker.close();
        if timeout(DRAIN, self.tracker.wait()).await.is_err() {
            tracing::info!(connections = self.tracker.len(), "ingress: closing open connections");
        }
    }
}

impl<F: Future<Output: Send> + Send + 'static> hyper::rt::Executor<F> for Tasks {
    fn execute(&self, task: F) {
        self.spawn(task);
    }
}

/// Serves every connection to `listener` in a task of its own, which goes on
/// when the listener is closed by dropping this.
pub async fn accept<F: Future<Output = ()> + Send + 'static>(
    listener: TcpListener,
    tasks: &Tasks,
    serve: impl Fn(TcpStream, SocketAddr) -> F,
) -> ! {
    loop {
        match listener.accept().await {
            Ok((tcp, peer)) => {
                if let Err(e) = tune(&tcp) {
                    tracing::debug!(%peer, "ingress: socket options: {e}");
                }
                tasks.spawn(serve(tcp, peer));
            }
            Err(e) => {
                tracing::warn!("ingress: accept: {e}");
                sleep(ERROR_PAUSE).await;
            }
        }
    }
}

/// Sends small writes at once and finds clients that are gone.
fn tune(tcp: &TcpStream) -> io::Result<()> {
    tcp.set_nodelay(true)?;
    let keepalive = TcpKeepalive::new().with_time(KEEPALIVE).with_interval(KEEPALIVE);
    SockRef::from(tcp).set_tcp_keepalive(&keepalive)
}

/// The client of one HTTP connection. It lives until the connection and what it
/// was upgraded to end.
pub struct Client {
    pub ip: IpAddr,
    /// Whether it came over TLS.
    pub https: bool,
    /// Counts the connection for the Ingress of its last request.
    open: Mutex<Option<Open>>,
}

impl Client {
    pub fn new(addr: SocketAddr, https: bool) -> Self {
        Self { ip: addr.ip().to_canonical(), https, open: Mutex::default() }
    }

    /// Counts the connection for an Ingress.
    pub fn serves(&self, stats: &Arc<Stats>) {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if open.as_ref().is_none_or(|o| !o.is_for(stats)) {
            *open = Some(Open::new(stats));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Protocol {
    Http1,
    Http2,
}

/// Serves HTTP on one connection until the client closes it, it idles or the
/// ingress stops. An upgraded connection goes on in a task of its own.
pub async fn serve_http<I, F>(io: I, protocol: Protocol, tasks: &Tasks, handle: impl Fn(Request<Incoming>) -> F)
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Future<Output = Response<Body>> + Send + 'static,
{
    let requests = watch::Sender::new(0);
    let service = service_fn(|request| {
        let active = Active::new(&requests);
        let response = handle(request);
        async move { Ok::<_, Infallible>(response.await.map(|body| body.with_guard(active))) }
    });
    let mut builder = auto::Builder::new(tasks.clone());
    // Header names as HTTP/1 software writes them, for clients that compare case.
    builder.http1().title_case_headers(true);
    builder.http2().max_concurrent_streams(MAX_STREAMS).max_header_list_size(MAX_HEADERS);
    let builder = match protocol {
        Protocol::Http1 => builder.http1_only(),
        Protocol::Http2 => builder.http2_only(),
    };
    let mut connection = pin!(builder.serve_connection_with_upgrades(TokioIo::new(io), service));
    let result = tokio::select! {
        result = &mut connection => result,
        () = async { tokio::select! { () = idle(&requests) => {}, () = tasks.closing.cancelled() => {} } } => {
            connection.as_mut().graceful_shutdown();
            let unanswered = async {
                sleep(DRAIN).await;
                // Cannot fail: `requests` is a sender.
                let _ = requests.subscribe().wait_for(|n| *n == 0).await;
            };
            tokio::select! {
                result = connection => result,
                () = unanswered => Ok(()),
            }
        }
    };
    if let Err(e) = result {
        tracing::debug!("ingress: connection: {e}");
    }
}

/// Ends when a connection waited too long for its first or next request.
async fn idle(requests: &watch::Sender<usize>) {
    let mut requests = requests.subscribe();
    let mut limit = FIRST_REQUEST;
    loop {
        // Waiting cannot fail while the caller holds the sender. A request that
        // came and went is a change too.
        if timeout(limit, requests.changed()).await.is_err() {
            return;
        }
        let _ = requests.wait_for(|n| *n == 0).await;
        limit = IDLE;
    }
}

/// A request that is not answered completely.
pub struct Active(watch::Sender<usize>);

impl Active {
    fn new(requests: &watch::Sender<usize>) -> Self {
        requests.send_modify(|n| *n += 1);
        Self(requests.clone())
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::Instant;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn limits_waiting_for_requests() {
        let start = Instant::now();
        let requests = watch::Sender::new(0);
        idle(&requests).await;
        assert_eq!(start.elapsed(), FIRST_REQUEST);

        let start = Instant::now();
        let clients = async {
            sleep(Duration::from_secs(5)).await;
            let long = Active::new(&requests);
            sleep(3 * IDLE).await;
            drop(long);
            sleep(IDLE / 2).await;
            drop(Active::new(&requests));
        };
        tokio::join!(idle(&requests), clients);
        assert_eq!(start.elapsed(), Duration::from_secs(5) + 3 * IDLE + IDLE / 2 + IDLE);
    }
}
