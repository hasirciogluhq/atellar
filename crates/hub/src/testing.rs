//! A Hub in the test process.

use std::net::SocketAddr;
use std::sync::Arc;

use atellar_store::{Memory, Store};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::{Config, Hub};

pub const ADMIN_TOKEN: &str = "admin-secret";

/// A serving Hub, stopped when dropped.
pub struct TestHub {
    pub hub: Hub,
    pub addr: SocketAddr,
    pub store: Arc<dyn Store>,
    /// Stops the Hub when cancelled.
    pub shutdown: CancellationToken,
    _stop: DropGuard,
}

/// The default configuration with throwaway keys.
pub fn config() -> Config {
    Config {
        listen: "127.0.0.1:0".into(),
        advertise: String::new(),
        database_url: String::new(),
        admin_token: ADMIN_TOKEN.into(),
        secret_keys: vec![vec![7; 32]],
        sans: Vec::new(),
        system_image: "atellar:test".into(),
        acme_directory: String::new(),
        acme_email: String::new(),
        acme_ca: Vec::new(),
        default_pool_v4: "10.128.0.0/9".parse().unwrap(),
        default_pool_v6: "fd00:a7e1:1::/48".parse().unwrap(),
        service_pool_v4: "10.96.0.0/12".parse().unwrap(),
        service_pool_v6: "fd00:a7e1:2::/108".parse().unwrap(),
        backbone_pool: "100.64.0.0/10".parse().unwrap(),
    }
}

impl TestHub {
    /// A Hub on an empty store in memory.
    pub async fn start() -> Self {
        Self::start_on(Arc::new(Memory::default())).await
    }

    /// Hubs started on the same store share it like replicas share a database.
    pub async fn start_on(store: Arc<dyn Store>) -> Self {
        Self::start_with(config(), store).await
    }

    pub async fn start_with(config: Config, store: Arc<dyn Store>) -> Self {
        let listener = atellar_pki::listen(&config.listen).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = CancellationToken::new();
        let config = Config { advertise: addr.to_string(), ..config };
        let hub = Hub::new(config, store.clone(), shutdown.clone()).await.unwrap();
        let serving = hub.clone();
        tokio::spawn(async move { serving.serve(listener).await.unwrap() });
        Self { hub, addr, store, _stop: shutdown.clone().drop_guard(), shutdown }
    }
}
