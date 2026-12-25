//! The link to the Manager. Losing it changes nothing on the node; the agent
//! keeps the last state.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::future::pending;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Result, bail};
use atellar_api::v1;
use atellar_auth::{Bearer, Credential};
use atellar_pki::{Issued, KeyPair, Transport};
use atellar_stream::{Feed, Items, Mirror};
use futures::StreamExt;
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::{Instant, MissedTickBehavior, interval, sleep_until, timeout};
use tokio_util::task::AbortOnDropHandle;
use v1::__buffa::oneof::{agent_message, agent_update};

use crate::container::{Dirs, Node};
use crate::credentials::Credentials;
use crate::lease::Lease;
use crate::logs::{self, log_path};

/// Log messages waiting for the stream; a slow Manager slows the reading.
const LOG_QUEUE: usize = 16;
const RENEW_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the Manager is asked to renew the node's lease.
const PING_EVERY: Duration = Duration::from_secs(1);
/// A Manager that stops answering for this long is left for another replica.
const SILENT_AFTER: Duration = Duration::from_secs(5);
/// How often the lease is looked at.
const LEASE_TICK: Duration = Duration::from_millis(500);

/// What the streams bring.
#[derive(Default)]
struct Live {
    desired: Mirror,
    /// Whether `desired` differs from what was last taken.
    changed: bool,
    /// Whether a stream is up and has brought everything.
    up: bool,
}

/// The pings of one stream.
#[derive(Default)]
struct Pings {
    /// When they were sent and for which peers they spoke, from the last
    /// answered one on.
    sent: VecDeque<(u64, Instant, Vec<String>)>,
    last: u64,
    answered: u64,
}

pub struct Manager {
    credentials: Mutex<Credentials>,
    path: PathBuf,
    log_dir: PathBuf,
    api_key: Credential,
    key_pair: KeyPair,
    /// The replica of the current stream.
    address: Mutex<String>,
    live: Mutex<Live>,
    /// Signaled when there is something new to act on.
    pub wake: Notify,
    /// What the node reports.
    pub state: Feed,
    pub health: watch::Sender<Vec<v1::PeerState>>,
    lease: Mutex<Lease>,
    was_fenced: AtomicBool,
    /// The peers to speak for.
    askers: Mutex<Vec<String>>,
    /// Never contended: one stream follows the other.
    messages: tokio::sync::Mutex<mpsc::Receiver<v1::AgentMessage>>,
}

fn lease_path(dirs: &Dirs) -> PathBuf {
    dirs.run.join("lease.json")
}

fn nodes_path(dirs: &Dirs) -> PathBuf {
    dirs.state.join("nodes.json")
}

fn message(msg: impl Into<agent_message::Msg>) -> v1::AgentMessage {
    v1::AgentMessage { msg: Some(msg.into()), ..Default::default() }
}

impl Manager {
    pub fn new(
        credentials: Credentials,
        path: PathBuf,
        log_dir: PathBuf,
        key_pair: KeyPair,
        messages: mpsc::Receiver<v1::AgentMessage>,
    ) -> Self {
        Self {
            path,
            log_dir,
            api_key: Credential::new(credentials.api_key.clone()),
            key_pair,
            address: credentials.managers[0].clone().into(),
            live: Mutex::default(),
            wake: Notify::new(),
            state: Feed::default(),
            health: watch::Sender::default(),
            lease: Lease::new(credentials.node.clone(), Instant::now()).into(),
            // Nothing runs until the first look at the lease.
            was_fenced: true.into(),
            askers: Mutex::default(),
            messages: messages.into(),
            credentials: credentials.into(),
        }
    }

    /// The desired state if it is complete and new since the last call.
    pub fn take_desired(&self) -> Option<Items> {
        let mut live = self.live.lock().unwrap();
        let new = live.desired.synced() && live.changed;
        new.then(|| {
            live.changed = false;
            live.desired.items().clone()
        })
    }

    /// Whether the node must stop what the Manager may replace.
    pub fn fenced(&self) -> bool {
        self.lease.lock().unwrap().fenced(Instant::now())
    }

    /// Goes on with the lease of the last agent.
    pub fn restore_lease(&self, dirs: &Dirs, running: bool) -> Result<()> {
        let nodes = fs::read(nodes_path(dirs)).ok().and_then(|nodes| serde_json::from_slice(&nodes).ok());
        let mut lease = self.lease.lock().unwrap();
        lease.set_nodes(nodes.unwrap_or_default());
        lease.load(&lease_path(dirs), running, Instant::now())
    }

    /// Takes the nodes of the cluster and keeps them for the next agent.
    pub fn set_nodes(&self, nodes: Vec<String>, dirs: &Dirs) {
        let saved = serde_json::to_vec(&nodes).map_err(anyhow::Error::from);
        if self.lease.lock().unwrap().set_nodes(nodes)
            && let Err(e) = saved.and_then(|saved| atellar_host::write_private(&nodes_path(dirs), &saved))
        {
            tracing::warn!("save the nodes of the cluster: {e:#}");
        }
    }

    /// Changes the lease and wakes the node when that fences it or ends that.
    fn change_lease<T>(&self, change: impl FnOnce(&mut Lease, Instant) -> T) -> T {
        let mut lease = self.lease.lock().unwrap();
        let now = Instant::now();
        let result = change(&mut lease, now);
        let fenced = lease.fenced(now);
        drop(lease);
        if self.was_fenced.swap(fenced, Ordering::Relaxed) != fenced {
            tracing::warn!(fenced, "contact with the Manager and the peers");
            self.wake.notify_one();
        }
        result
    }

    /// Takes the Manager's answer to a ping sent at `sent` for `peers`.
    pub fn granted(&self, sent: Instant, peers: &[String], lease: Duration) {
        let synced = self.live.lock().unwrap().up;
        self.change_lease(|l, now| {
            // What was fenced may run elsewhere: only the state from the Manager
            // tells.
            let lease = if l.fenced(now) && !synced { Duration::ZERO } else { lease };
            l.granted(sent, peers, lease, now);
        });
    }

    /// Consults the peers while the Manager is silent, and speaks for those that
    /// lost it.
    pub async fn keep_lease(&self, node: &Node) -> ! {
        let mut tick = interval(LEASE_TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            self.change_lease(|lease, now| {
                let ask = lease.asks(now).then(|| lease.fenced(now));
                let (answers, askers) = node.network.consult(lease.standing(), ask);
                *self.askers.lock().unwrap() = askers;
                lease.observe(&answers, now);
                if let Err(e) = lease.save(&lease_path(&node.dirs), now) {
                    tracing::warn!("save the lease: {e:#}");
                }
            });
        }
    }

    fn client(&self, address: &str) -> Result<v1::ManagerServiceClient<Bearer<Transport>>> {
        let ca_pem = self.credentials.lock().unwrap().ca_pem.clone();
        let (transport, config) = atellar_pki::connect(&ca_pem, address, None)?;
        Ok(v1::ManagerServiceClient::new(Bearer::new(transport, self.api_key.clone()), config))
    }

    /// Keeps a stream to the leading replica open: the node's state goes up as a
    /// feed, desired state comes down into a mirror.
    pub async fn follow(&self) -> ! {
        let managers = self.credentials.lock().unwrap().managers.clone();
        let run = |address: String| async move {
            let ended = self.sync(&address).await;
            self.disconnected();
            ended
        };
        atellar_stream::follow(managers, run).await
    }

    async fn sync(&self, address: &str) -> Result<()> {
        let (mut send, mut receive) = self.client(address)?.sync().await?.into_split();
        self.start_snapshot();
        self.address.lock().unwrap().replace_range(.., address);
        let (log_tx, mut log_rx) = mpsc::channel(LOG_QUEUE);
        let pings = Mutex::new(Pings::default());
        let ping_now = Notify::new();
        // Only a Manager that answered once is known to answer.
        let answered = watch::Sender::new(None::<Instant>);
        let write = async {
            let mut messages = self.messages.lock().await;
            let mut state = pin!(self.state.serve());
            let mut health = self.health.subscribe();
            // The Manager plans the paths of the node when it has its state. One
            // that restarted needs the health first to keep them.
            if !health.borrow().is_empty() {
                health.mark_changed();
            }
            let mut tick = interval(PING_EVERY);
            tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                let next = tokio::select! {
                    biased;
                    _ = tick.tick() => self.ping(&pings),
                    () = ping_now.notified() => self.ping(&pings),
                    Ok(()) = health.changed() => {
                        message(v1::PeerHealth { peers: health.borrow_and_update().clone(), ..Default::default() })
                    }
                    Some(changes) = state.next() => message(changes),
                    Some(next) = messages.recv() => next,
                    Some(data) = log_rx.recv() => message(data),
                };
                if send.send(next).await.is_err() {
                    break;
                }
            }
            // The reader learns why the stream broke.
            pending::<()>().await
        };
        let read = async {
            // The logs being read end with the stream.
            let mut logs = HashMap::new();
            while let Some(update) = receive.message().await? {
                match update.to_owned_message().msg {
                    Some(agent_update::Msg::Changes(changes)) => self.apply(*changes),
                    Some(agent_update::Msg::Log(request)) => self.serve_log(*request, &mut logs, &log_tx),
                    Some(agent_update::Msg::Pong(pong)) => {
                        answered.send_replace(Some(Instant::now()));
                        self.pong(&pings, &pong);
                        if pong.lease_seconds == 0 {
                            ping_now.notify_one();
                        }
                    }
                    None => {}
                }
            }
            Ok(())
        };
        let silent = async {
            let mut answers = answered.subscribe();
            loop {
                let last = *answers.borrow_and_update();
                let end = async {
                    match last {
                        Some(last) => sleep_until(last + SILENT_AFTER).await,
                        None => pending().await,
                    }
                };
                tokio::select! {
                    () = end => bail!("the Manager does not answer"),
                    Ok(()) = answers.changed() => {}
                }
            }
        };
        tokio::select! {
            ended = read => ended,
            ended = silent => ended,
            () = write => unreachable!("the writer never ends"),
        }
    }

    fn ping(&self, pings: &Mutex<Pings>) -> v1::AgentMessage {
        let peers = self.askers.lock().unwrap().clone();
        let mut pings = pings.lock().unwrap();
        pings.last += 1;
        let id = pings.last;
        pings.sent.push_back((id, Instant::now(), peers.clone()));
        message(v1::Ping { id, answered: pings.answered, peers, ..Default::default() })
    }

    fn pong(&self, pings: &Mutex<Pings>, pong: &v1::Pong) {
        let mut pings = pings.lock().unwrap();
        while let Some((id, sent, peers)) = pings.sent.pop_front_if(|(id, ..)| *id <= pong.id) {
            if id == pong.id {
                pings.answered = id;
                self.granted(sent, &peers, Duration::from_secs(pong.lease_seconds.max(0) as u64));
            }
        }
    }

    /// Readies the mirror for the snapshot of a new stream.
    pub fn start_snapshot(&self) {
        self.live.lock().unwrap().desired.reset();
    }

    pub fn disconnected(&self) {
        self.live.lock().unwrap().up = false;
    }

    pub fn apply(&self, changes: v1::Changes) {
        let mut live = self.live.lock().unwrap();
        live.changed |= !live.desired.apply(changes).is_empty();
        if !live.desired.synced() {
            return;
        }
        if !live.up {
            // Also when it brought nothing new: the first snapshot of a node
            // without containers is empty.
            (live.up, live.changed) = (true, true);
            tracing::info!("synced with the Manager");
        }
        drop(live);
        self.wake.notify_one();
    }

    fn serve_log(
        &self,
        request: v1::LogRequest,
        running: &mut HashMap<String, AbortOnDropHandle<()>>,
        out: &mpsc::Sender<v1::LogData>,
    ) {
        running.retain(|id, task| !task.is_finished() && *id != request.id);
        if request.cancel {
            return;
        }
        let path = log_path(&self.log_dir, &request.namespace, &request.name);
        let (id, out) = (request.id.clone(), out.clone());
        let task = tokio::spawn(async move { logs::serve(&path, &request, &out).await });
        running.insert(id, AbortOnDropHandle::new(task));
    }

    /// Replaces the node's API key and certificate well before the key expires.
    /// The file tells how old they are at most: only renewals write it.
    pub async fn keep_credentials(&self) -> ! {
        let modified = fs::metadata(&self.path).and_then(|m| m.modified());
        atellar_auth::keep_renewed(modified.unwrap_or(UNIX_EPOCH), || self.renew()).await
    }

    async fn renew(&self) -> Result<()> {
        let request = atellar_pki::certificate_request()?;
        let address = self.address.lock().unwrap().clone();
        let node = self.credentials.lock().unwrap().node.clone();
        let renew = v1::RenewNodeRequest { csr_pem: request.csr_pem, node, ..Default::default() };
        let renewed = timeout(RENEW_TIMEOUT, self.client(&address)?.renew_node(renew)).await??.into_owned();
        self.key_pair.set(&Issued { cert_pem: renewed.cert_pem.clone(), key_pem: request.key_pem.clone() })?;
        self.api_key.set(renewed.api_key.clone());
        let mut credentials = self.credentials.lock().unwrap();
        credentials.api_key = renewed.api_key;
        credentials.cert_pem = renewed.cert_pem;
        credentials.key_pem = request.key_pem;
        credentials.save(&self.path)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::SystemTime;

    use atellar_api::{ResourceKind, resource};
    use atellar_auth::{self as auth, Authenticator, Interceptor, Principal};
    use atellar_pki::testing::Pki;
    use atellar_pki::{Identity, Kind, parse_csr};
    use atellar_stream::not_leader;
    use connectrpc::{
        ConnectRpcService, Encodable, InboundStream, RequestContext, Response, ServiceRequest, ServiceResult,
        ServiceStream,
    };
    use futures::stream;
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::tests::{container, namespace};

    const PUBLIC: &[&str] = &["/atellar.v1.ManagerService/RegisterNode"];

    /// One Manager replica; a standby names the leader.
    struct Replica {
        pki: Arc<Pki>,
        leader: Option<String>,
        /// What agents send, and what they get, over all streams.
        messages: mpsc::UnboundedSender<v1::AgentMessage>,
        updates: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<v1::AgentUpdate>>>,
    }

    impl Replica {
        fn check_leader(&self) -> Result<(), connectrpc::ConnectError> {
            self.leader.as_ref().map_or(Ok(()), |leader| Err(not_leader(leader)))
        }

        /// Signs a CSR as the Hub does.
        fn sign(&self, csr_pem: &str) -> String {
            let node = Identity::new(Kind::Node, "eu", "n1");
            self.pki.ca.sign(&parse_csr(csr_pem).unwrap(), &node, SystemTime::now()).unwrap()
        }
    }

    /// The key "old" is replaced by "new" when it is renewed.
    #[async_trait::async_trait]
    impl Authenticator for Replica {
        async fn authenticate(&self, credential: &str) -> Result<Principal, auth::Error> {
            let known = ["old", "new"].contains(&credential);
            known.then(|| node_principal(credential)).ok_or(auth::Error::Invalid)
        }
    }

    fn node_principal(credential: &str) -> Principal {
        Principal {
            ty: v1::SubjectType::Node,
            scopes: Some(auth::NODE_SCOPES),
            name: credential.to_owned(),
            cluster: "eu".into(),
            key_hash: None,
            expires: None,
        }
    }

    impl v1::ManagerService for Replica {
        async fn register_node<'a>(
            &'a self,
            _: RequestContext,
            request: ServiceRequest<'_, v1::RegisterNodeRequest>,
        ) -> ServiceResult<impl Encodable<v1::RegisterNodeResponse> + Send + use<'a>> {
            self.check_leader()?;
            let request = request.to_owned_message();
            assert_eq!((request.token.as_str(), request.labels.len()), ("token", 1));
            Response::ok(v1::RegisterNodeResponse {
                node: format!("{}-1", request.name),
                cluster: "eu".into(),
                api_key: "old".into(),
                backbone_ip: "100.64.0.1".into(),
                cert_pem: self.sign(&request.csr_pem),
                ca_pem: self.pki.ca.pem().into(),
                ..Default::default()
            })
        }

        async fn renew_node<'a>(
            &'a self,
            _: RequestContext,
            request: ServiceRequest<'_, v1::RenewNodeRequest>,
        ) -> ServiceResult<impl Encodable<v1::RenewNodeResponse> + Send + use<'a>> {
            self.check_leader()?;
            let request = request.to_owned_message();
            let cert_pem = self.sign(&request.csr_pem);
            Response::ok(v1::RenewNodeResponse { api_key: "new".into(), cert_pem, ..Default::default() })
        }

        async fn sync(
            &self,
            ctx: RequestContext,
            mut messages: InboundStream<v1::AgentMessage>,
        ) -> ServiceResult<ServiceStream<impl Encodable<v1::AgentUpdate> + Send + use<>>> {
            self.check_leader()?;
            assert!(auth::principal(&ctx).is_some());
            let sent = self.messages.clone();
            tokio::spawn(async move {
                while let Some(Ok(message)) = messages.next().await {
                    let message = message.to_owned_message();
                    if !matches!(message.msg, Some(agent_message::Msg::Ping(_))) {
                        let _ = sent.send(message);
                    }
                }
            });
            // An empty update ends the stream.
            let updates = stream::unfold(self.updates.clone(), |updates| async move {
                let update = updates.lock().await.recv().await?;
                update.msg.is_some().then_some((Ok(update), updates))
            });
            Response::ok(updates.boxed())
        }

        async fn subscribe(
            &self,
            _: RequestContext,
            _: InboundStream<v1::WorkloadMessage>,
        ) -> ServiceResult<ServiceStream<impl Encodable<v1::WorkloadUpdate> + Send + use<>>> {
            Err::<Response<ServiceStream<v1::WorkloadUpdate>>, _>(not_leader(""))
        }
    }

    async fn serve(replica: Replica) -> (String, AbortOnDropHandle<Result<()>>) {
        let key_pair = replica.pki.key_pair(&Identity::new(Kind::Manager, "eu", "manager"));
        let replica = Arc::new(replica);
        let service = ConnectRpcService::new(v1::ManagerServiceServer::from_arc(replica.clone()))
            .with_limits(atellar_pki::limits())
            .with_interceptor(Interceptor::new(replica, PUBLIC));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let router = axum::Router::new().fallback_service(service);
        let serve = async move { atellar_pki::serve(listener, router, &key_pair, CancellationToken::new()).await };
        (address, AbortOnDropHandle::new(tokio::spawn(serve)))
    }

    /// Joins through a standby, holds the stream to the leader, reports, applies,
    /// serves logs, comes back after the stream broke and renews its credentials.
    #[tokio::test]
    async fn joins_and_follows_the_leader() {
        let pki = Arc::new(Pki::default());
        let (messages, mut received) = mpsc::unbounded_channel();
        let (updates, queue) = mpsc::unbounded_channel();
        let queue = Arc::new(tokio::sync::Mutex::new(queue));
        let replica = |leader| Replica { pki: pki.clone(), leader, messages: messages.clone(), updates: queue.clone() };
        let (leader, _leader) = serve(replica(None)).await;
        let (standby, _standby) = serve(replica(Some(leader.clone()))).await;

        let labels = HashMap::from([("zone".into(), "a".into())]);
        let ca_hash = pki.ca.hash().to_string();
        let credentials = crate::join(vec![standby.clone()], "token", &ca_hash, "n", labels).await.unwrap();
        assert_eq!((credentials.node.as_str(), &credentials.managers), ("n-1", &vec![standby]));
        assert!(credentials.wireguard_key.parse::<atellar_backbone::PrivateKey>().is_ok());
        let wrong = Pki::default().ca.hash().to_string();
        assert!(crate::join(vec![leader.clone()], "token", &wrong, "n", HashMap::new()).await.is_err());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.json");
        credentials.save(&path).unwrap();
        let issued = Issued { cert_pem: credentials.cert_pem.clone(), key_pem: credentials.key_pem.clone() };
        let key_pair = KeyPair::new(&issued, &credentials.ca_pem).unwrap();
        let (events, queued) = mpsc::channel(4);
        let log_dir = dir.path().join("log");
        let manager = Arc::new(Manager::new(credentials.clone(), path.clone(), log_dir.clone(), key_pair, queued));
        manager.state.put("containers/web/api", resource(container("api")));
        let following = manager.clone();
        let _follow = AbortOnDropHandle::new(tokio::spawn(async move { following.follow().await }));
        let mut next = async || timeout(Duration::from_secs(30), received.recv()).await.unwrap().unwrap().msg.unwrap();

        // The first message is the snapshot of the node.
        let agent_message::Msg::State(state) = next().await else { panic!("no state first") };
        assert_eq!((state.changes.len(), state.changes[1].synced), (2, true));
        assert!(manager.take_desired().is_none());

        let put = |key: &str, r| v1::Change { key: key.into(), put: r, ..Default::default() };
        let synced = || v1::Change { synced: true, ..Default::default() };
        let send =
            |msg: Option<agent_update::Msg>| updates.send(v1::AgentUpdate { msg, ..Default::default() }).unwrap();
        let change = |changes| send(Some(v1::Changes { changes, ..Default::default() }.into()));
        change(vec![put("namespaces//web", resource(namespace()).into())]);
        change(vec![put("containers/web/api", resource(container("api")).into()), synced()]);
        timeout(Duration::from_secs(30), manager.wake.notified()).await.unwrap();
        let desired = manager.take_desired().unwrap();
        assert!(matches!(desired["containers/web/api"].kind, Some(ResourceKind::Container(_))));
        assert!(manager.take_desired().is_none(), "nothing new");

        events.send(message(v1::Event { reason: "Unhealthy".into(), ..Default::default() })).await.unwrap();
        assert!(matches!(next().await, agent_message::Msg::Event(e) if e.reason == "Unhealthy"));
        manager.health.send_replace(vec![v1::PeerState { up: true, ..Default::default() }]);
        assert!(matches!(next().await, agent_message::Msg::PeerHealth(h) if h.peers.len() == 1));

        // One log is read to its end, another followed until it is canceled.
        fs::create_dir_all(log_dir.join("web")).unwrap();
        let line = "{\"log\":\"hi\\n\",\"stream\":\"stderr\",\"time\":\"2026-01-01T00:00:00Z\"}\n";
        fs::write(log_dir.join("web/api.log"), line).unwrap();
        let log = |id: &str, follow, cancel| {
            let (namespace, name) = ("web".into(), "api".into());
            let request = v1::LogRequest { id: id.into(), namespace, name, follow, cancel, ..Default::default() };
            send(Some(request.into()));
        };
        log("f", true, false);
        assert!(matches!(next().await, agent_message::Msg::Log(l) if l.id == "f" && l.lines[0].text == "hi"));
        log("f", true, true);
        log("a", false, false);
        assert!(matches!(next().await, agent_message::Msg::Log(l) if l.id == "a" && l.lines[0].stream == "stderr"));
        assert!(matches!(next().await, agent_message::Msg::Log(l) if l.id == "a" && l.done));

        manager.renew().await.unwrap();
        let renewed = Credentials::load(&path).unwrap();
        assert_eq!((renewed.api_key.as_str(), manager.api_key.get().as_str()), ("new", "new"));
        assert!(renewed.cert_pem != credentials.cert_pem && renewed.wireguard_key == credentials.wireguard_key);

        assert!(manager.fenced());
        send(Some(v1::Pong { id: 1, lease_seconds: 60, ..Default::default() }.into()));
        timeout(Duration::from_secs(30), manager.wake.notified()).await.unwrap();
        assert!(!manager.fenced());

        // The stream ends; the new one starts with the health of the peers and a
        // snapshot of both sides, and what the Manager no longer sends is gone.
        send(None);
        assert!(matches!(next().await, agent_message::Msg::PeerHealth(h) if h.peers.len() == 1));
        let agent_message::Msg::State(state) = next().await else { panic!("no state first") };
        assert_eq!(state.changes.len(), 2);
        change(vec![put("namespaces//web", resource(namespace()).into())]);
        change(vec![synced()]);
        timeout(Duration::from_secs(30), manager.wake.notified()).await.unwrap();
        assert_eq!(manager.take_desired().unwrap().keys().collect::<Vec<_>>(), ["namespaces//web"]);
    }
}
