//! Several Hubs may share one database and all serve the API, but a Manager
//! streams to only one of them. Each Hub with an advertised address announces
//! itself and the clusters whose stream it holds as keys that expire. The
//! others send what needs a stream to that Hub: Manager messages through Relay,
//! container logs by forwarding the call. Flow watches gather the flows of
//! every Hub.

use std::time::Duration;

use atellar_api::v1;
use atellar_auth::equal;
use atellar_pki::Transport;
use connectrpc::client::{CallOptions, ClientConfig};
use connectrpc::{ConnectError, RequestContext};
use http::HeaderName;
use http::header::AUTHORIZATION;
use tokio::time::interval;
use v1::__buffa::oneof::hub_update;

use crate::Hub;
use crate::managers::update;

const TTL: Duration = Duration::from_secs(60);
const RELAY_TIMEOUT: Duration = Duration::from_secs(10);
const PEER_PREFIX: &str = "hub/peer/";
/// Marks a call one Hub forwarded to another, which serves it itself.
const FORWARDED: HeaderName = HeaderName::from_static("atellar-forwarded");

fn holder_key(cluster: &str) -> String {
    format!("hub/cluster/{cluster}")
}

impl Hub {
    /// Keeps the keys of this Hub and of the clusters it holds alive.
    pub(crate) async fn keep_announced(&self) {
        let mut tick = interval(TTL / 3);
        loop {
            tick.tick().await;
            self.announce(&format!("{PEER_PREFIX}{}", self.config.advertise), &[]).await;
            let clusters: Vec<_> = self.managers.lock().unwrap().keys().cloned().collect();
            for cluster in clusters {
                self.hold(&cluster).await;
            }
        }
    }

    /// Records that this Hub holds the stream of the cluster's Manager.
    pub(crate) async fn hold(&self, cluster: &str) {
        self.announce(&holder_key(cluster), self.config.advertise.as_bytes()).await;
    }

    async fn announce(&self, key: &str, value: &[u8]) {
        if self.config.advertise.is_empty() {
            return;
        }
        if let Err(e) = self.store.set_key(key, value, Some(TTL)).await {
            tracing::warn!(key, "announce: {e:#}");
        }
    }

    /// The address of the other Hub that holds the cluster's stream, if any.
    pub(crate) async fn holder(&self, cluster: &str) -> Option<String> {
        let key = holder_key(cluster);
        let holder = self.store.list_keys(&key).await.ok()?.remove(&key)?;
        String::from_utf8(holder).ok().filter(|addr| *addr != self.config.advertise)
    }

    /// Drops the holder key of a cluster whose stream this Hub lost. Returns
    /// false when another Hub has taken it over.
    pub(crate) async fn release(&self, cluster: &str) -> bool {
        if self.config.advertise.is_empty() {
            return true;
        }
        if self.holder(cluster).await.is_some() {
            return false;
        }
        if let Err(e) = self.store.delete_key(&holder_key(cluster)).await {
            tracing::warn!(cluster, "release: {e:#}");
        }
        true
    }

    /// The addresses of the other live Hubs.
    pub(crate) async fn peers(&self) -> Vec<String> {
        let peers = self.store.list_keys(PEER_PREFIX).await.unwrap_or_default();
        let addrs = peers.into_keys().map(|key| key[PEER_PREFIX.len()..].to_owned());
        addrs.filter(|addr| *addr != self.config.advertise).collect()
    }

    /// A client's transport to another Hub, which has the same CA.
    pub(crate) fn connect(&self, addr: &str) -> Result<(Transport, ClientConfig), ConnectError> {
        atellar_pki::connect(self.ca_pem(), addr, None).map_err(|e| ConnectError::internal(format!("{e:#}")))
    }

    /// Sends a message to a cluster's Manager, over this Hub's stream or
    /// through the Hub that holds it. Without a stream it is dropped: the
    /// Manager gets the current state when it connects.
    pub(crate) async fn deliver(&self, cluster: &str, msg: impl Into<hub_update::Msg>) {
        let update = update(msg);
        if self.send_to_manager(cluster, update.clone()) {
            return;
        }
        if let Some(addr) = self.holder(cluster).await
            && let Err(e) = self.relay_to(&addr, cluster, update).await
        {
            tracing::warn!(hub = addr, cluster, "relay: {e}");
        }
    }

    async fn relay_to(&self, addr: &str, cluster: &str, update: v1::HubUpdate) -> Result<(), ConnectError> {
        let (transport, config) = self.connect(addr)?;
        let options = CallOptions::default()
            .with_timeout(RELAY_TIMEOUT)
            .with_header(AUTHORIZATION, format!("Bearer {}", self.config.admin_token));
        let request = v1::RelayRequest { cluster: cluster.to_owned(), update: update.into(), ..Default::default() };
        v1::HubServiceClient::new(transport, config).relay_with_options(request, options).await?;
        Ok(())
    }

    /// Whether a call carries the token that only Hubs and admins have.
    pub(crate) fn is_hub(&self, ctx: &RequestContext) -> bool {
        let token = ctx.header(AUTHORIZATION).and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "));
        token.is_some_and(|token| equal(token, &self.config.admin_token))
    }
}

pub(crate) fn is_forwarded(ctx: &RequestContext) -> bool {
    ctx.header(FORWARDED).is_some()
}

/// The options that forward a call to another Hub as the same caller.
pub(crate) fn forward(ctx: &RequestContext) -> CallOptions {
    let credential = ctx.header(AUTHORIZATION).map(|v| (AUTHORIZATION, v.clone()));
    CallOptions::default().with_header(FORWARDED, "1").with_headers(credential)
}
