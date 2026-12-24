use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use connectrpc::Limits;
use connectrpc::server::ConnectionConfig;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::{KeyPair, MAX_DECODED, MAX_MESSAGE, PING_INTERVAL, server_config};

/// The time open calls get to finish on shutdown.
const DRAIN: Duration = Duration::from_secs(5);
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);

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
