//! The Hub process, the brain of every cluster. It serves the public API,
//! owns namespaces, address blocks, identities and the CA, places workloads on
//! clusters and keeps one sync stream per Manager.

// The handlers name the response types that the generated traits leave open.
#![allow(refining_impl_trait)]

mod access;
mod acme;
mod api;
mod audit;
mod crypt;
mod feeds;
mod flows;
mod hub_service;
mod join;
mod kinds;
mod logs;
mod managers;
mod owners;
mod peers;
mod placement;
mod reports;
mod seed;
mod template;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::ops::Deref;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use atellar_api::v1;
use atellar_events::Broker;
use atellar_pki::{Ca, Identity, KeyPair};
use atellar_store::{Error, Kind, ListOptions, Object, Postgres, Store, Table, new_id};
use connectrpc::ConnectRpcService;
use ipnet::{Ipv4Net, Ipv6Net};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};
use tokio::time::{interval, sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::{AbortOnDropHandle, TaskTracker};

use crypt::Crypt;
use managers::Connection;

/// The time writes and closing streams get to finish on shutdown.
/// The only call without a credential: it brings a join token.
const JOIN: &str = "/atellar.v1.HubService/RegisterManager";
const DRAIN: Duration = Duration::from_secs(5);
const EVENT_RETENTION: Duration = Duration::from_secs(3600);
const PRUNE_EVENTS_EVERY: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Config {
    /// `host:port`; without a host every address.
    pub listen: String,
    /// The `host:port` other Hubs sharing the database reach this one at,
    /// empty for a single Hub. They need the same admin token and secret keys.
    pub advertise: String,
    pub database_url: String,
    /// The bootstrap and break-glass credential.
    pub admin_token: String,
    /// Encrypt Secrets and the CA key. The first one encrypts, the others only
    /// decrypt (key rotation).
    pub secret_keys: Vec<Vec<u8>>,
    /// Extra names and addresses of the Hub's certificate.
    pub sans: Vec<String>,
    /// Runs the DNS and ingress DaemonSets.
    pub system_image: String,
    /// The ACME directory of the ingress; empty for its default.
    pub acme_directory: String,
    pub acme_email: String,
    /// The PEM CA of an ACME server that is not publicly trusted.
    pub acme_ca: Vec<u8>,
    /// Container addresses of Default namespaces.
    pub default_pool_v4: Ipv4Net,
    pub default_pool_v6: Ipv6Net,
    /// Service addresses of Default namespaces.
    pub service_pool_v4: Ipv4Net,
    pub service_pool_v6: Ipv6Net,
    /// One address for each node.
    pub backbone_pool: Ipv4Net,
}

/// Serves the API and the Manager streams. Clones share it.
#[derive(Clone)]
pub struct Hub(Arc<Inner>);

pub struct Inner {
    config: Config,
    store: Arc<dyn Store>,
    crypt: Crypt,
    ca: Ca,
    key_pair: KeyPair,
    flows: Broker<v1::Flow>,
    /// The Manager streams this Hub holds, by cluster.
    managers: Mutex<HashMap<String, Arc<Connection>>>,
    /// Wakes the feed task when a Manager connected.
    connected: Notify,
    /// The open log requests by ID.
    logs: Mutex<HashMap<String, mpsc::Sender<v1::LogData>>>,
    /// What must finish before the process ends.
    tasks: TaskTracker,
    shutdown: CancellationToken,
}

impl Deref for Hub {
    type Target = Inner;

    fn deref(&self) -> &Inner {
        &self.0
    }
}

/// Runs a Hub on its PostgreSQL database until `shutdown`.
pub async fn run(config: Config, shutdown: CancellationToken) -> Result<()> {
    let store = Arc::new(Postgres::open(&config.database_url).await?);
    let listener = atellar_pki::listen(&config.listen).await?;
    Hub::new(config, store, shutdown).await?.serve(listener).await
}

impl Hub {
    /// Loads or creates the CA and seeds the built-in objects.
    pub async fn new(config: Config, store: Arc<dyn Store>, shutdown: CancellationToken) -> Result<Self> {
        ensure!(!config.admin_token.is_empty(), "admin token is required");
        let crypt = Crypt::new(&config.secret_keys)?;
        let ca = load_ca(&*store, &crypt).await.context("ca")?;
        let key_pair = KeyPair::new(&ca.issue(&identity(&config), SystemTime::now())?, ca.pem())?;
        let hub = Self(Arc::new(Inner {
            config,
            store,
            crypt,
            ca,
            key_pair,
            flows: Broker::default(),
            managers: Mutex::default(),
            connected: Notify::new(),
            logs: Mutex::default(),
            tasks: TaskTracker::new(),
            shutdown,
        }));
        hub.seed().await.context("seed")?;
        hub.reencrypt().await.context("re-encrypt secrets")?;
        Ok(hub)
    }

    /// The CA every component pins.
    pub fn ca_pem(&self) -> &str {
        self.ca.pem()
    }

    /// Serves until the shutdown given to [`Hub::new`].
    pub async fn serve(&self, listener: TcpListener) -> Result<()> {
        tracing::info!(addr = %listener.local_addr()?, ca = %self.ca.hash(), "hub serving");
        let service = ConnectRpcService::new(kinds::router(Arc::new(self.clone())))
            .with_limits(atellar_pki::limits())
            .with_interceptor(atellar_auth::Interceptor::new(Arc::new(self.clone()), &[JOIN]));
        // Subscribed before the first Manager can connect.
        let feeds = self.clone().keep_feeds(self.store.subscribe());
        let hub = self.clone();
        let _background = AbortOnDropHandle::new(tokio::spawn(async move {
            tokio::join!(feeds, hub.keep_announced(), hub.prune_events(), hub.keep_certificate(), hub.keep_owned());
        }));
        let join = service.clone().with_limits(atellar_pki::join_limits());
        let router = axum::Router::new().route_service(JOIN, join).fallback_service(service);
        atellar_pki::serve(listener, router, &self.key_pair, self.shutdown.clone()).await?;
        self.tasks.close();
        if timeout(DRAIN, self.tasks.wait()).await.is_err() {
            tracing::warn!("stopped before every write finished");
        }
        Ok(())
    }

    async fn keep_certificate(&self) {
        let renew = || std::future::ready(self.ca.issue(&identity(&self.config), SystemTime::now()));
        self.key_pair.keep_renewed(renew).await;
    }

    async fn prune_events(&self) {
        let mut tick = interval(PRUNE_EVENTS_EVERY);
        loop {
            tick.tick().await;
            if let Err(e) = self.prune_events_before(SystemTime::now() - EVENT_RETENTION).await {
                tracing::warn!("prune events: {e:#}");
            }
        }
    }

    async fn prune_events_before(&self, cutoff: SystemTime) -> Result<(), Error> {
        for event in self.table::<v1::Event>().list(&ListOptions::default()).await? {
            if atellar_api::system_time(&event.last_time) < cutoff {
                self.discard(Kind::Events, &event.meta.namespace, &event.meta.name).await?;
            }
        }
        Ok(())
    }

    fn table<T: Object>(&self) -> Table<T> {
        Table::new(self.store.clone())
    }

    /// Changes an object if it exists and `f` returns true. Returns whether it
    /// exists.
    async fn change<T: Object>(&self, meta: &v1::Meta, f: impl FnMut(&mut T) -> bool) -> Result<bool, Error> {
        match self.table().mutate(&meta.namespace, &meta.name, f).await {
            Ok(_) => Ok(true),
            Err(Error::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Creates an object unless its name is taken, for example by another Hub
    /// that does the same at the same time.
    async fn create_missing<T: Object>(&self, object: T) -> Result<(), Error> {
        match self.table().create(object, "").await {
            Ok(_) | Err(Error::Exists) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Deletes an object if it exists.
    async fn discard(&self, kind: Kind, namespace: &str, name: &str) -> Result<(), Error> {
        match self.store.delete(kind, namespace, name).await {
            Ok(_) | Err(Error::NotFound) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

fn identity(config: &Config) -> Identity {
    Identity::new(atellar_pki::Kind::Hub, "", "hub").with_sans(&config.sans)
}

/// Reads the CA from the store or creates it once.
async fn load_ca(store: &dyn Store, crypt: &Crypt) -> Result<Ca> {
    loop {
        let keys = store.list_keys("pki/").await?;
        if let Some(cert) = keys.get("pki/ca.crt") {
            let key = crypt.open(keys.get("pki/ca.key").context("the CA key is missing")?).context("CA key")?;
            return Ca::parse(std::str::from_utf8(cert)?, std::str::from_utf8(&key)?);
        }
        if claim(store, "pki-init").await? {
            let (ca, key) = Ca::create(SystemTime::now())?;
            store.set_key("pki/ca.key", &crypt.seal(key.as_bytes()), None).await?;
            store.set_key("pki/ca.crt", ca.pem().as_bytes(), None).await?;
            return Ok(ca);
        }
    }
}

/// Whether the caller is the one to create something that several Hubs found
/// missing at the same time. The others look again after a moment.
async fn claim(store: &dyn Store, name: &str) -> Result<bool, Error> {
    let holder = new_id("hub");
    let claimed = store.acquire_lease(name, &holder, Duration::from_secs(10)).await? == holder;
    if !claimed {
        sleep(Duration::from_millis(200)).await;
    }
    Ok(claimed)
}
