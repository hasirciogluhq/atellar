use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use atellar_api::v1;
use atellar_auth::{Bearer, Credential, Interceptor};
use atellar_pki::{Issued, KeyPair, Transport};
use atellar_store::{Memory, Postgres, Store};
use atellar_stream::{Feed, Mirror};
use connectrpc::{ConnectError, ConnectRpcService};
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, Notify, SetOnce, mpsc};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

use crate::agents::Agent;
use crate::cluster::Cluster;
use crate::controller::Liveness;
use crate::credentials::Credentials;
use crate::feeds::Access;
use crate::paths::Facts;
use crate::reconcile::Reconciler;
use crate::service::Service;
use crate::workloads::Workload;
use crate::{hub, probe};

/// The only call without a credential: it brings a join token.
const JOIN: &str = "/atellar.v1.ManagerService/RegisterNode";
const LEASE: &str = "manager";
const LEASE_TTL: Duration = Duration::from_secs(15);
const RENEW_LEASE_EVERY: Duration = Duration::from_secs(3);
/// A leader that cannot renew the lease for this long stops before another
/// replica takes over: two would let two copies of a container run.
const STEP_DOWN_AFTER: Duration = Duration::from_secs(12);
/// How often the leader looks which nodes are silent.
const CHECK_NODES_EVERY: Duration = Duration::from_millis(500);

/// How many events, flows and log lines may wait for the Hub.
const HUB_QUEUE: usize = 256;

const HUB_TIMEOUT: Duration = Duration::from_secs(10);

/// One Manager replica.
pub struct Config {
    /// `host:port`; without a host every address.
    pub listen: String,
    /// The `host:port` nodes reach this replica on.
    pub advertise: String,
    /// The file from [`join`](crate::join).
    pub credentials: PathBuf,
    /// Empty keeps the state in memory, which allows a single replica only.
    pub database_url: String,
}

/// Runs a replica until `shutdown`; fails when it loses its leadership.
pub async fn run(config: Config, shutdown: CancellationToken) -> Result<()> {
    let credentials = Credentials::load(&config.credentials)?;
    let store: Arc<dyn Store> = if config.database_url.is_empty() {
        Arc::new(Memory::default())
    } else {
        Arc::new(Postgres::open(&config.database_url).await?)
    };
    let listener = atellar_pki::listen(&config.listen).await?;
    let manager = Manager::new(credentials, config.credentials, config.advertise, store, &shutdown)?;
    Arc::new(manager).serve(listener).await
}

pub struct Manager {
    /// The name of its cluster.
    pub name: String,
    pub cluster: Cluster,
    pub access: Access,
    pub hub_address: String,
    pub hub: v1::HubServiceClient<Bearer<Transport>>,
    keys: v1::ApiKeyServiceClient<Bearer<Transport>>,
    api_key: Credential,
    key_pair: KeyPair,
    /// As in the file at `path`.
    credentials: Mutex<Credentials>,
    path: PathBuf,
    store: Arc<dyn Store>,
    live: Mutex<Live>,
    /// Wakes the reconcile loop.
    pub wake: Arc<Notify>,
    /// Wakes the public address probe when an agent connected.
    pub connected: Notify,
    /// The cluster's state as the Hub gets it.
    pub up: Feed,
    /// Set when `up` is complete enough for the Hub.
    pub up_ready: SetOnce<()>,
    /// What else goes to the Hub, best effort.
    pub to_hub: mpsc::Sender<v1::ManagerMessage>,
    /// The other end, taken by one Hub stream after the other.
    pub hub_messages: AsyncMutex<mpsc::Receiver<v1::ManagerMessage>>,
    /// Ends every stream.
    pub stop: CancellationToken,
}

/// What the streams know at the moment.
#[derive(Default)]
pub struct Live {
    /// The advertised address of the leader, empty while there is none.
    leader: String,
    /// The Hub's objects for this cluster.
    pub hub: Mirror,
    /// Whether `hub` was complete once. The controllers wait for it, so a
    /// Manager restarted while the Hub is down removes nothing.
    pub hub_synced: bool,
    pub hub_connected: bool,
    /// `hub` changed since the last reconcile pass.
    pub hub_changed: bool,
    /// Something else than the Hub and the cluster changed since then.
    pub changed: bool,
    /// Nodes that joined and are not in `hub` yet, where a missing node counts
    /// as deleted.
    pub joined: HashSet<String>,
    /// Nodes this Manager lost and got back from the Hub, until their agents
    /// reported, and the containers those reported that it lost as well.
    pub restored: HashMap<String, HashMap<String, v1::Container>>,
    pub agents: HashMap<String, Weak<Agent>>,
    pub workloads: Vec<Weak<Workload>>,
    /// Set while this replica leads.
    pub liveness: Option<Liveness>,
    /// The lease of the nodes as the Hub has it.
    pub lease: Option<Duration>,
    /// Nodes with a longer lease in the store than the one they last got.
    pub shortened: HashMap<String, Duration>,
    pub facts: Facts,
}

impl Manager {
    pub fn new(
        credentials: Credentials,
        path: PathBuf,
        advertise: String,
        store: Arc<dyn Store>,
        shutdown: &CancellationToken,
    ) -> Result<Self> {
        let issued = Issued { cert_pem: credentials.cert_pem.clone(), key_pem: credentials.key_pem.clone() };
        let key_pair = KeyPair::new(&issued, &credentials.ca_pem).context("manager certificate")?;
        let (transport, config) = atellar_pki::connect(&credentials.ca_pem, &credentials.hub, None)?;
        let api_key = Credential::new(credentials.api_key.clone());
        let transport = Bearer::new(transport, api_key.clone());
        let (to_hub, hub_messages) = mpsc::channel(HUB_QUEUE);
        let wake = Arc::<Notify>::default();
        Ok(Self {
            name: credentials.cluster.clone(),
            cluster: Cluster::new(store.clone(), wake.clone()),
            access: Access {
                hub: credentials.hub.clone(),
                manager: advertise,
                ca_pem: credentials.ca_pem.clone(),
                cluster_key: credentials.cluster_key.clone(),
            },
            hub_address: credentials.hub.clone(),
            hub: v1::HubServiceClient::new(transport.clone(), config.clone()),
            keys: v1::ApiKeyServiceClient::new(transport, config),
            api_key,
            key_pair,
            credentials: Mutex::new(credentials),
            path,
            store,
            live: Mutex::default(),
            wake,
            connected: Notify::new(),
            up: Feed::default(),
            up_ready: SetOnce::new(),
            to_hub,
            hub_messages: AsyncMutex::new(hub_messages),
            stop: shutdown.child_token(),
        })
    }

    pub fn live(&self) -> MutexGuard<'_, Live> {
        self.live.lock().unwrap()
    }

    /// Asks for a reconcile pass after a change that neither the Hub nor the
    /// cluster has.
    pub fn changed(&self) {
        self.live().changed = true;
        self.wake.notify_one();
    }

    /// Queues a message for the Hub, or drops it when the Hub does not keep up.
    pub fn send_to_hub(&self, message: v1::ManagerMessage) {
        let _ = self.to_hub.try_send(message);
    }

    /// Refuses a call when another replica leads.
    pub fn check_leader(&self) -> Result<(), ConnectError> {
        let live = self.live();
        if live.leader == self.access.manager { Ok(()) } else { Err(atellar_stream::not_leader(&live.leader)) }
    }

    /// Serves until the shutdown or until the leadership is lost.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) -> Result<()> {
        let _stop = self.stop.clone().drop_guard();
        tracing::info!(cluster = self.name, addr = %listener.local_addr()?, "manager listening");
        let service = ConnectRpcService::new(v1::ManagerServiceServer::new(Service(self.clone())))
            .with_limits(atellar_pki::limits())
            .with_interceptor(Interceptor::new(self.clone(), &[JOIN]));
        let join = service.clone().with_limits(atellar_pki::join_limits());
        let router = axum::Router::new().route_service(JOIN, join).fallback_service(service);
        tokio::select! {
            served = atellar_pki::serve(listener, router, &self.key_pair, self.stop.clone()) => served,
            Some(Err(e)) = self.stop.run_until_cancelled(self.work()) => Err(e),
        }
    }

    async fn work(self: &Arc<Self>) -> Result<Infallible> {
        tokio::select! {
            ended = self.lead() => ended,
            never = self.key_pair.keep_renewed(|| self.renew_certificate()) => never,
            never = self.keep_api_key() => never,
        }
    }

    /// Waits for the lease and then does the work of the leader.
    async fn lead(self: &Arc<Self>) -> Result<Infallible> {
        while let Err(e) = self.become_leader().await {
            tracing::warn!("become leader: {e:#}");
            sleep(RENEW_LEASE_EVERY).await;
        }
        tracing::info!(cluster = self.name, "leading cluster");
        let mut tasks = JoinSet::new();
        let manager = self.clone();
        tasks.spawn(async move { manager.keep_lease().await });
        let manager = self.clone();
        tasks.spawn(async move { manager.watch_nodes().await });
        let manager = self.clone();
        tasks.spawn(async move { hub::follow(&manager).await });
        let manager = self.clone();
        tasks.spawn(async move { probe::run(&manager).await });
        tasks.spawn(Reconciler::new(self.clone()).run());
        tasks.join_next().await.context("the leader has nothing to do")??
    }

    /// Returns once this replica holds the lease and knows the cluster.
    async fn become_leader(&self) -> Result<()> {
        loop {
            let holder = self.store.acquire_lease(LEASE, &self.access.manager, LEASE_TTL).await?;
            if holder == self.access.manager {
                self.cluster.load().await?;
                let mut live = self.live();
                live.liveness = Some(Liveness::new(Instant::now()));
                live.leader = holder;
                return Ok(());
            }
            self.live().leader = holder;
            sleep(RENEW_LEASE_EVERY).await;
        }
    }

    pub async fn keep_lease(&self) -> Result<Infallible> {
        let mut renewed = Instant::now();
        loop {
            sleep(RENEW_LEASE_EVERY).await;
            let start = Instant::now();
            let renew = self.store.acquire_lease(LEASE, &self.access.manager, LEASE_TTL);
            match timeout_at(renewed + STEP_DOWN_AFTER, renew).await.context("the leader lease ran out")? {
                Ok(holder) if holder != self.access.manager => bail!("lost the leader lease"),
                Ok(_) => renewed = start,
                Err(e) => tracing::warn!("renew the leader lease: {e:#}"),
            }
        }
    }

    /// Wakes the reconcile loop as soon as a node goes silent or comes back.
    async fn watch_nodes(&self) -> Result<Infallible> {
        let mut tick = interval(CHECK_NODES_EVERY);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if !self.check_nodes().is_empty() {
                self.wake.notify_one();
            }
        }
    }

    async fn renew_certificate(&self) -> Result<Issued> {
        let request = atellar_pki::certificate_request()?;
        let issue = v1::IssueCertificateRequest { csr_pem: request.csr_pem, ..Default::default() };
        let cert_pem = timeout(HUB_TIMEOUT, self.hub.issue_certificate(issue)).await??.into_owned().cert_pem;
        let issued = Issued { cert_pem, key_pem: request.key_pem };
        self.save(|c| {
            c.cert_pem.clone_from(&issued.cert_pem);
            c.key_pem.clone_from(&issued.key_pem);
        });
        Ok(issued)
    }

    /// Replaces the Hub API key well before it expires. The file says how old
    /// the key is at most: only renewals write it.
    async fn keep_api_key(&self) -> ! {
        let modified = std::fs::metadata(&self.path).and_then(|m| m.modified());
        let renew = || async {
            let secret = self.keys.renew_api_key(v1::RenewApiKeyRequest::default()).await?.into_owned().secret;
            self.api_key.set(secret.clone());
            self.save(|c| c.api_key = secret);
            Ok(())
        };
        atellar_auth::keep_renewed(modified.unwrap_or(UNIX_EPOCH), renew).await
    }

    fn save(&self, change: impl FnOnce(&mut Credentials)) {
        let mut credentials = self.credentials.lock().unwrap();
        change(&mut credentials);
        if let Err(e) = credentials.save(&self.path) {
            tracing::error!("{e:#}");
        }
    }
}

/// An error of the Hub as the answer to a call that is passed on to it, without
/// the headers of its response.
pub fn relayed(e: ConnectError) -> ConnectError {
    let mut relayed = ConnectError::new(e.code, "");
    (relayed.message, relayed.details) = (e.message, e.details);
    relayed
}
