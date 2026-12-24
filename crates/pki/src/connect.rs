use std::time::Duration;

use anyhow::{Context, Result};
use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
use hyper_rustls::{FixedServerNameResolver, HttpsConnectorBuilder};
use hyper_util::client::legacy::connect::HttpConnector;
use rustls::pki_types::ServerName;

use crate::{KeyPair, MAX_DECODED, MAX_MESSAGE, PING_INTERVAL, SERVER_NAME, client_config};

/// The time for one address of a host to accept a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How many calls may wait for a connection being established.
const MAX_WAITING: usize = 1024;

/// One HTTP/2 connection to a Hub or Manager, shared by its clones.
pub type Transport = SharedHttp2Connection;

/// The transport and configuration of generated clients for the Hub or Manager
/// at `addr` (`host:port`), which must have a certificate of the CA for
/// [`SERVER_NAME`]. `key_pair` is presented as client certificate. It connects
/// on the first call and again after the connection was lost.
pub fn connect(ca_pem: &str, addr: &str, key_pair: Option<&KeyPair>) -> Result<(Transport, ClientConfig)> {
    let uri: http::Uri = format!("https://{addr}").parse().with_context(|| format!("address {addr:?}"))?;
    let mut tls = client_config(ca_pem, key_pair)?;
    // The connector sets it itself and refuses to replace it.
    tls.alpn_protocols.clear();
    let mut tcp = HttpConnector::new();
    tcp.enforce_http(false);
    tcp.set_nodelay(true);
    tcp.set_connect_timeout(Some(CONNECT_TIMEOUT));
    let connector = HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_only()
        .with_server_name_resolver(FixedServerNameResolver::new(ServerName::try_from(SERVER_NAME)?))
        .enable_http2()
        .wrap_connector(tcp);
    let transport = Http2Connection::builder()
        .keep_alive_interval(PING_INTERVAL)
        .lazy_with_connector(connector, uri.clone())
        .shared(MAX_WAITING);
    let config = ClientConfig::new(uri)
        .with_default_max_message_size(MAX_MESSAGE)
        .with_default_element_memory_limit(MAX_DECODED);
    Ok((transport, config))
}
