use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use atellar_auth::{Action, allows, workload_scopes};
use atellar_pki::{Identity, KeyPair, Kind};
use bytes::{Bytes, BytesMut};
use h2::server::SendResponse;
use h2::{Reason, RecvStream, SendStream};
use http::{Method, Request, Response, StatusCode};
use nix::sys::socket::{setsockopt, sockopt};
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::{ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, warn};

use crate::{CONNECTION_WINDOW, FRAME, HANDSHAKE_TIMEOUT, NAMESPACE_HEADER, Target, io_error, lost, poll_window, tune};

/// What a client may send on a stream before the container reads it.
const STREAM_WINDOW: u32 = 1 << 20;
/// Clients open another connection for more.
const MAX_STREAMS: u32 = 250;
const READ_SIZE: usize = FRAME as usize;

/// How the host reaches a container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// Through the host's own network.
    Host,
    /// Through a routing domain: from a socket bound to its VRF device and
    /// marked with its conntrack zone, so routing and conntrack treat it like
    /// the domain's traffic.
    Domain { vrf: String, zone: u16 },
}

impl Route {
    pub async fn connect(&self, addr: SocketAddr) -> io::Result<TcpStream> {
        let socket = if addr.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
        if let Self::Domain { vrf, zone } = self {
            setsockopt(&socket, sockopt::BindToDevice, &vrf.into())?;
            setsockopt(&socket, sockopt::Mark, &(*zone).into())?;
        }
        let tcp = socket.connect(addr).await?;
        tune(&tcp)?;
        Ok(tcp)
    }
}

type Lookup = dyn Fn(&Target) -> Option<Route> + Send + Sync;

/// Accepts tunnels from the ingress workload.
pub struct Server {
    tls: TlsAcceptor,
    lookup: Arc<Lookup>,
}

impl Server {
    /// Presents the node certificate in `key_pair` and trusts clients of the
    /// CA. `lookup` tells how to reach a target when it is a container on this
    /// node.
    pub fn new(
        key_pair: &KeyPair,
        ca_pem: &str,
        lookup: impl Fn(&Target) -> Option<Route> + Send + Sync + 'static,
    ) -> Result<Self> {
        let config = atellar_pki::server_config(key_pair, Some(ca_pem))?;
        Ok(Self { tls: Arc::new(config).into(), lookup: Arc::new(lookup) })
    }

    /// Serves tunnels until it is dropped, which closes them.
    pub async fn serve(&self, listener: TcpListener) -> ! {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((tcp, peer)) => {
                        let (tls, lookup) = (self.tls.clone(), self.lookup.clone());
                        connections.spawn(async move {
                            if let Err(e) = serve_connection(tls, lookup, tcp).await {
                                debug!(%peer, "origin connection: {e:#}");
                            }
                        });
                    }
                    Err(e) => {
                        warn!("origin: accept: {e}");
                        sleep(Duration::from_millis(100)).await;
                    }
                },
                Some(_) = connections.join_next() => {}
            }
        }
    }
}

async fn serve_connection(tls: TlsAcceptor, lookup: Arc<Lookup>, tcp: TcpStream) -> Result<()> {
    tune(&tcp)?;
    let tls = timeout(HANDSHAKE_TIMEOUT, tls.accept(tcp)).await.context("TLS handshake")??;
    let certificates = tls.get_ref().1.peer_certificates().unwrap_or_default();
    admit(&Identity::of(certificates.first().context("no client certificate")?)?)?;
    let mut connection = h2::server::Builder::new()
        .initial_window_size(STREAM_WINDOW)
        .initial_connection_window_size(CONNECTION_WINDOW)
        .max_frame_size(FRAME)
        .max_concurrent_streams(MAX_STREAMS)
        .handshake(tls)
        .await?;
    let mut lost = pin!(lost(connection.ping_pong().expect("taken once")));
    let mut tunnels = JoinSet::new();
    loop {
        tokio::select! {
            accepted = connection.accept() => match accepted {
                Some(request) => {
                    let (request, response) = request?;
                    tunnels.spawn(tunnel(lookup.clone(), request, response));
                }
                None => return Ok(()),
            },
            Some(_) = tunnels.join_next() => {}
            () = &mut lost => bail!("client does not answer"),
        }
    }
}

/// Admits only workloads that hold the ingress scope.
fn admit(id: &Identity) -> Result<()> {
    if id.kind == Kind::Workload && allows(workload_scopes(&id.name).unwrap_or_default(), Action::WorkloadIngress) {
        return Ok(());
    }
    warn!(kind = %id.kind, cluster = id.cluster, name = id.name, "origin: rejected client");
    bail!("{} {}/{} may not open tunnels", id.kind, id.cluster, id.name)
}

async fn tunnel(lookup: Arc<Lookup>, request: Request<RecvStream>, mut response: SendResponse<Bytes>) {
    let mut container = match open(&*lookup, &request, &mut response).await {
        Ok(tcp) => tcp,
        Err(status) => {
            // Fails when the client is gone.
            let _ = response.send_response(answer(status), true);
            return;
        }
    };
    let Ok(mut to_client) = response.send_response(answer(StatusCode::OK), false) else { return };
    let (from_container, to_container) = container.split();
    let aborted = async {
        // The container may still answer after the client's last data.
        if upload(request.into_body(), to_container).await.is_ok() {
            std::future::pending().await
        }
    };
    tokio::select! {
        // The container's FIN ends the whole stream, also while the client still sends.
        result = download(from_container, &mut to_client) => if result.is_err() {
            to_client.send_reset(Reason::CONNECT_ERROR);
        },
        () = aborted => {}
    }
}

fn answer(status: StatusCode) -> Response<()> {
    let mut response = Response::new(());
    *response.status_mut() = status;
    response
}

/// Connects to the container a request names.
async fn open(
    lookup: &Lookup,
    request: &Request<RecvStream>,
    response: &mut SendResponse<Bytes>,
) -> Result<TcpStream, StatusCode> {
    if request.method() != Method::CONNECT {
        return Err(StatusCode::METHOD_NOT_ALLOWED);
    }
    let target = parse_target(request).ok_or(StatusCode::BAD_REQUEST)?;
    let route = lookup(&target).ok_or(StatusCode::FORBIDDEN)?;
    let connected = tokio::select! {
        connected = route.connect(target.addr) => connected,
        _ = poll_fn(|cx| response.poll_reset(cx)) => Err(io::ErrorKind::ConnectionAborted.into()),
    };
    connected.map_err(|e| {
        debug!(namespace = target.namespace_id, addr = %target.addr, "origin: dial container: {e}");
        StatusCode::BAD_GATEWAY
    })
}

fn parse_target<B>(request: &Request<B>) -> Option<Target> {
    let addr: SocketAddr = request.uri().authority()?.as_str().parse().ok()?;
    if matches!(addr, SocketAddr::V6(v6) if v6.scope_id() != 0) {
        return None;
    }
    let namespace_id = request.headers().get(NAMESPACE_HEADER)?.to_str().ok()?.parse().ok()?;
    Some(Target { namespace_id, addr })
}

/// Passes the client's data and its end on. It ends early when the container
/// takes no more, and fails when the client aborted the stream.
async fn upload(mut from: RecvStream, mut to: WriteHalf<'_>) -> Result<(), h2::Error> {
    while let Some(data) = from.data().await {
        let data = data?;
        if to.write_all(&data).await.is_err() {
            return Ok(());
        }
        from.flow_control().release_capacity(data.len())?;
    }
    // Fails when the container closed the connection.
    let _ = to.shutdown().await;
    Ok(())
}

async fn download(from: ReadHalf<'_>, to: &mut SendStream<Bytes>) -> io::Result<()> {
    let mut buf = BytesMut::new();
    loop {
        from.readable().await?;
        if buf.capacity() < READ_SIZE / 4 {
            buf.reserve(READ_SIZE);
        }
        match from.try_read_buf(&mut buf) {
            Ok(0) => return to.send_data(Bytes::new(), true).map_err(io_error),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                // Idle tunnels hold no buffer.
                buf = BytesMut::new();
                continue;
            }
            Err(e) => return Err(e),
        }
        let mut data = buf.split().freeze();
        while !data.is_empty() {
            let window = poll_fn(|cx| poll_window(to, data.len(), cx)).await?;
            to.send_data(data.split_to(window), false).map_err(io_error)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_targets() {
        let target = |namespace_id, addr: &str| Some(Target { namespace_id, addr: addr.parse().unwrap() });
        for (authority, namespace, want) in [
            ("10.0.0.2:80", Some("7"), target(7, "10.0.0.2:80")),
            ("[fd00::2]:80", Some("4294967295"), target(u32::MAX, "[fd00::2]:80")),
            ("10.0.0.2:80", Some("4294967296"), None),
            ("10.0.0.2:80", Some("-1"), None),
            ("10.0.0.2:80", None, None),
            ("10.0.0.2", Some("7"), None),
            ("web:80", Some("7"), None),
        ] {
            let mut request = Request::connect(authority);
            if let Some(namespace) = namespace {
                request = request.header(NAMESPACE_HEADER, namespace);
            }
            assert_eq!(parse_target(&request.body(()).unwrap()), want, "{authority} {namespace:?}");
        }
    }
}
