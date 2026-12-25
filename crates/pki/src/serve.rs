use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use connectrpc::Limits;
use connectrpc::server::ConnectionConfig;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::{KeyPair, MAX_DECODED, MAX_MESSAGE, PING_INTERVAL, server_config};

/// The time open calls get to finish on shutdown.
const DRAIN: Duration = Duration::from_secs(5);
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_JOIN: usize = 64 << 10;

/// Listens on `addr` (`host:port`); without a host on every address of both
/// families, or of IPv4 alone where the kernel has no IPv6.
pub async fn listen(addr: &str) -> Result<TcpListener> {
    let listener = match addr.strip_prefix(':') {
        Some(port) => match TcpListener::bind(format!("[::]:{port}")).await {
            Err(e) if e.kind() != ErrorKind::AddrInUse => TcpListener::bind(format!("0.0.0.0:{port}")).await,
            r => r,
        },
        None => TcpListener::bind(addr).await,
    };
    listener.with_context(|| format!("listen on {addr}"))
}

/// Serves the API over TLS until `shutdown`, then lets open calls finish for a
/// few seconds and cuts the rest, such as streams that never end by themselves.
pub async fn serve(
    listener: TcpListener,
    router: Router,
    key_pair: &KeyPair,
    shutdown: CancellationToken,
) -> Result<()> {
    let config =
        ConnectionConfig::new().with_header_read_timeout(HEADER_TIMEOUT).with_http2_keepalive_interval(PING_INTERVAL);
    let server = connectrpc::axum::serve_tls(listener, router, Arc::new(server_config(key_pair, None)?))
        .with_connection_config(config)
        .with_graceful_shutdown(shutdown.clone().cancelled_owned())
        .into_future();
    let drained = async {
        shutdown.cancelled().await;
        tokio::time::sleep(DRAIN).await;
    };
    tokio::select! {
        res = server => Ok(res?),
        () = drained => Ok(()),
    }
}

/// The request limits of the Hub's and the Manager's services, matching what
/// [`connect`](crate::connect) accepts in responses.
pub fn limits() -> Limits {
    Limits::default()
        .with_max_request_body_size(MAX_MESSAGE)
        .with_max_message_size(MAX_MESSAGE)
        .with_element_memory_limit(MAX_DECODED)
}

/// The request limits of the calls that need no credential, so that strangers
/// cannot fill the memory. A token, a CSR and labels fit well.
pub fn join_limits() -> Limits {
    Limits::default().with_max_request_body_size(MAX_JOIN).with_max_message_size(MAX_JOIN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn listens_on_every_address() {
        let listener = listen(":0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        assert!(listen(&format!(":{port}")).await.is_err(), "the port was taken twice");
        assert!(listen("127.0.0.1:0").await.unwrap().local_addr().unwrap().ip().is_loopback());
        assert!(listen("nowhere").await.is_err());
    }
}
