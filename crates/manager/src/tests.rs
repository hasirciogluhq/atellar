//! The Manager between a real Hub and fake agents and workloads.

mod operators;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use atellar_api::v1::{self, ContainerPhase, JoinTokenKind, NodeState, SubjectType};
use atellar_api::{ResourceKind, resource, timestamp};
use atellar_auth::{Bearer, Credential};
use atellar_client::Client;
use atellar_hub::testing::{ADMIN_TOKEN, TestHub};
use atellar_pki::Transport;
use atellar_pki::testing::Pki;
use atellar_store::{Memory, Store};
use atellar_stream::{Feed, Mirror, leader, object_key};
use connectrpc::{ConnectError, ErrorCode};
use futures::StreamExt;
use tempfile::TempDir;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use v1::__buffa::oneof::{agent_message, agent_update, mount, workload_message, workload_update};

use crate::manager::Manager;
use crate::{Credentials, join};

/// Opens a stream and pumps its messages. The generated clients have a type of
/// their own for every stream.
macro_rules! open {
    ($client:expr, $method:ident) => {{
        let (out, mut messages) = mpsc::unbounded_channel();
        let (received, updates) = mpsc::unbounded_channel();
        let client = $client;
        let task = tokio::spawn(async move {
            let (mut send, mut receive) = client.$method().await.unwrap().into_split();
            let write = async {
                while let Some(message) = messages.recv().await {
                    if send.send(message).await.is_err() {
                        break;
                    }
                }
                std::future::pending::<()>().await
            };
            let read = async {
                loop {
                    let update = receive.message().await.map(|u| u.map(|u| u.to_owned_message()));
                    let Some(update) = update.transpose() else { return };
                    let failed = update.is_err();
                    if received.send(update).is_err() || failed {
                        return;
                    }
                }
            };
            tokio::select! { () = read => {}, () = write => {} }
        });
        Peer { out, updates, _task: AbortOnDropHandle::new(task) }
    }};
}

const DEADLINE: Duration = Duration::from_secs(20);

type ManagerClient = v1::ManagerServiceClient<Bearer<Transport>>;

/// Waits until `check` returns something.
async fn eventually<T>(what: &str, mut check: impl AsyncFnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(found) = check().await {
            return found;
        }
        assert!(start.elapsed() < DEADLINE, "timed out waiting for {what}");
        sleep(Duration::from_millis(20)).await;
    }
}

fn meta(namespace: &str, name: &str) -> v1::Meta {
    v1::Meta { namespace: namespace.into(), name: name.into(), ..Default::default() }
}

fn get(namespace: &str, name: &str) -> v1::GetRequest {
    v1::GetRequest { namespace: namespace.into(), name: name.into(), ..Default::default() }
}

/// A Hub and the credentials of the cluster "eu".
struct Fixture {
    _hub: TestHub,
    admin: Client,
    credentials: Credentials,
    dir: TempDir,
}

/// A serving replica, killed when dropped.
struct Replica {
    manager: Arc<Manager>,
    address: String,
    ca_pem: String,
    task: AbortOnDropHandle<anyhow::Result<()>>,
    shutdown: CancellationToken,
}

impl Drop for Replica {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

impl Fixture {
    async fn start() -> Self {
        let hub = TestHub::start().await;
        let hub_address = hub.addr.to_string();
        let admin = Client::new(&hub_address, ADMIN_TOKEN, hub.hub.ca_pem()).unwrap();
        let token = join_token(&admin, JoinTokenKind::Manager).await;
        let credentials = join(&hub_address, &token.secret, &token.ca_cert_hash).await.unwrap();
        assert_eq!(credentials.cluster, "eu");
        let namespace = v1::Namespace { meta: meta("", "web").into(), ..Default::default() };
        let request = v1::CreateNamespaceRequest { namespace: namespace.into(), ..Default::default() };
        admin.namespaces.create_namespace(request).await.unwrap();
        Self { _hub: hub, admin, credentials, dir: tempfile::tempdir().unwrap() }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("manager.json")
    }

    async fn replica(&self, store: Arc<dyn Store>) -> Replica {
        replica(self.credentials.clone(), self.path(), store).await
    }

    async fn join_node(&self, replica: &Replica, name: &str) -> v1::RegisterNodeResponse {
        let token = join_token(&self.admin, JoinTokenKind::Node).await.secret;
        eventually("the manager", async || {
            let request = v1::RegisterNodeRequest {
                token: token.clone(),
                name: name.into(),
                csr_pem: atellar_pki::certificate_request().unwrap().csr_pem,
                wireguard_public_key: format!("key of {name}"),
                ..Default::default()
            };
            Some(replica.client("").register_node(request).await.ok()?.into_owned())
        })
        .await
    }

    /// Creates a Deployment, which the Hub can only place on a connected cluster.
    async fn deploy(&self, name: &str, replicas: i32) {
        self.connected().await;
        let spec = v1::ContainerSpec { image: "nginx".into(), ..Default::default() };
        let labels = [("app".to_owned(), name.to_owned())].into_iter().collect();
        let deployment = v1::Deployment {
            meta: meta("web", name).into(),
            replicas,
            template: v1::Template { labels, spec: spec.into(), ..Default::default() }.into(),
            ..Default::default()
        };
        let request = v1::CreateDeploymentRequest { deployment: deployment.into(), ..Default::default() };
        self.admin.deployments.create_deployment(request).await.unwrap();
    }

    async fn label(&self, node: &str, labels: buffa::Map<String, String>) {
        eventually("the node to get its label", async || {
            let mut found = self.admin.nodes.get_node(get("", node)).await.ok()?.into_owned();
            found.meta.get_or_insert_default().labels.clone_from(&labels);
            self.admin.nodes.update_node(found).await.ok()
        })
        .await;
    }

    async fn hub_container(&self, name: &str) -> Result<v1::Container, ConnectError> {
        Ok(self.admin.containers.get_container(get("web", name)).await?.into_owned())
    }

    async fn connected(&self) {
        eventually("the cluster to connect", async || {
            let cluster = self.admin.clusters.get_cluster(get("", "eu")).await.ok()?.into_owned();
            cluster.status.connected.then_some(())
        })
        .await;
    }
}

async fn join_token(admin: &Client, kind: JoinTokenKind) -> v1::CreateJoinTokenResponse {
    let token = v1::JoinToken { kind: kind.into(), cluster: "eu".into(), ..Default::default() };
    let request = v1::CreateJoinTokenRequest { join_token: token.into(), ..Default::default() };
    admin.join_tokens.create_join_token(request).await.unwrap().into_owned()
}

async fn replica(credentials: Credentials, path: PathBuf, store: Arc<dyn Store>) -> Replica {
    credentials.save(&path).unwrap();
    let listener = atellar_pki::listen("127.0.0.1:0").await.unwrap();
    let (address, shutdown) = (listener.local_addr().unwrap().to_string(), CancellationToken::new());
    let ca_pem = credentials.ca_pem.clone();
    let manager = Arc::new(Manager::new(credentials, path, address.clone(), store, &shutdown).unwrap());
    let task = AbortOnDropHandle::new(tokio::spawn(manager.clone().serve(listener)));
    Replica { manager, address, ca_pem, task, shutdown }
}

impl Replica {
    fn client(&self, credential: &str) -> ManagerClient {
        let (transport, config) = atellar_pki::connect(&self.ca_pem, &self.address, None).unwrap();
        ManagerClient::new(Bearer::new(transport, Credential::new(credential)), config)
    }

    fn agent(&self, node: &str, token: &str, containers: &[v1::Container]) -> Agent {
        let state = Feed::default();
        heartbeat(&state, node);
        for c in containers {
            state.put(&object_key("containers", &c.meta), resource(c.clone()));
        }
        let peer = open!(self.client(token), sync);
        let (reported, out) = (state.serve(), peer.out.clone());
        let task = tokio::spawn(reported.for_each(move |changes| {
            let _ = out.send(agent_message(changes));
            std::future::ready(())
        }));
        Agent {
            state,
            peer,
            wanted: Mirror::default(),
            logs: Vec::new(),
            pong: v1::Pong::default(),
            _reports: AbortOnDropHandle::new(task),
        }
    }

    /// A workload that sent its first message.
    fn workload(&self, name: &str, kinds: &[&str]) -> Workload {
        let key = &self.manager.access.cluster_key;
        let token = atellar_auth::workload_token(key, name, "eu", SystemTime::now());
        let peer = open!(self.client(&token), subscribe);
        let kinds = kinds.iter().map(|k| k.to_string()).collect();
        let subscribe = v1::Subscribe { kinds, node: "n1".into(), ..Default::default() };
        let workload = Workload { peer, wanted: Mirror::default(), leases: Vec::new(), certificate: String::new() };
        workload.send(subscribe);
        workload
    }
}

/// The far end of a stream; ends when dropped.
struct Peer<Out, In> {
    out: UnboundedSender<Out>,
    updates: UnboundedReceiver<Result<In, ConnectError>>,
    _task: AbortOnDropHandle<()>,
}

impl<Out, In> Peer<Out, In> {
    /// The next message; `None` when the stream ended.
    async fn next(&mut self, what: &str) -> Option<Result<In, ConnectError>> {
        timeout(DEADLINE, self.updates.recv()).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    /// How the stream ends.
    async fn end(&mut self) -> Result<(), ConnectError> {
        loop {
            match self.next("the end of a stream").await {
                None => return Ok(()),
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e),
            }
        }
    }
}

/// Reports a node.
fn heartbeat(state: &Feed, node: &str) {
    let status = v1::NodeStatus {
        addresses: vec!["10.0.0.5/24".into()],
        capacity: v1::NodeResources { cpu_millis: 4000, memory_bytes: 8 << 30, ..Default::default() }.into(),
        runtime_classes: vec![v1::RuntimeClass::Runc.into()],
        last_heartbeat: timestamp(SystemTime::now()).into(),
        ..Default::default()
    };
    let node = v1::Node { meta: meta("", node).into(), status: status.into(), ..Default::default() };
    state.put(&object_key("nodes", &node.meta), resource(node));
}

fn agent_message(msg: impl Into<agent_message::Msg>) -> v1::AgentMessage {
    v1::AgentMessage { msg: Some(msg.into()), ..Default::default() }
}

struct Agent {
    /// What it reports.
    state: Feed,
    peer: Peer<v1::AgentMessage, v1::AgentUpdate>,
    /// Its desired state.
    wanted: Mirror,
    logs: Vec<v1::LogRequest>,
    /// The last answer to a ping.
    pong: v1::Pong,
    _reports: AbortOnDropHandle<()>,
}

impl Agent {
    /// Receives until `check` returns something.
    async fn until<T>(&mut self, what: &str, mut check: impl FnMut(&Self) -> Option<T>) -> T {
        loop {
            if let Some(found) = check(self) {
                return found;
            }
            match self.peer.next(what).await.expect("the stream ended").unwrap().msg {
                Some(agent_update::Msg::Changes(changes)) => drop(self.wanted.apply(*changes)),
                Some(agent_update::Msg::Log(request)) => self.logs.push(*request),
                Some(agent_update::Msg::Pong(pong)) => self.pong = *pong,
                None => {}
            }
        }
    }

    /// Without those of the system workloads.
    fn containers(&self) -> Vec<&v1::Container> {
        let containers = self.wanted.items().values().filter_map(|r| match &r.kind {
            Some(ResourceKind::Container(c)) if c.meta.namespace == "web" => Some(&**c),
            _ => None,
        });
        containers.collect()
    }

    /// Waits for a container with an address.
    async fn container(&mut self) -> v1::Container {
        let placed = |a: &Self| a.containers().into_iter().find(|c| !c.status.ipv4.is_empty()).cloned();
        self.until("a container", placed).await
    }

    /// Pings until it has a lease, speaking for `peers`. Returns the seconds of
    /// the lease.
    async fn lease(&mut self, peers: &[&str]) -> i32 {
        loop {
            let id = self.pong.id + 1;
            let peers = peers.iter().map(|p| p.to_string()).collect();
            let ping = v1::Ping { id, answered: self.pong.id, peers, ..Default::default() };
            self.peer.out.send(agent_message(ping)).unwrap();
            let lease = self.until("a pong", |a| (a.pong.id == id).then_some(a.pong.lease_seconds)).await;
            if lease > 0 {
                return lease;
            }
        }
    }

    fn report(&self, c: &v1::Container, phase: ContainerPhase) -> v1::Container {
        let mut c = c.clone();
        let status = c.status.get_or_insert_default();
        (status.phase, status.ready) = (phase.into(), phase == ContainerPhase::Running);
        self.state.put(&object_key("containers", &c.meta), resource(c.clone()));
        c
    }
}

struct Workload {
    peer: Peer<v1::WorkloadMessage, v1::WorkloadUpdate>,
    wanted: Mirror,
    leases: Vec<String>,
    certificate: String,
}

impl Workload {
    fn send(&self, msg: impl Into<workload_message::Msg>) {
        self.peer.out.send(v1::WorkloadMessage { msg: Some(msg.into()), ..Default::default() }).unwrap();
    }

    async fn until(&mut self, what: &str, mut check: impl FnMut(&Self) -> bool) {
        while !check(self) {
            match self.peer.next(what).await.expect("the stream ended").unwrap().msg {
                Some(workload_update::Msg::Changes(changes)) => drop(self.wanted.apply(*changes)),
                Some(workload_update::Msg::Lease(host)) => self.leases.push(host),
                Some(workload_update::Msg::CertPem(cert)) => self.certificate = cert,
                None => {}
            }
        }
    }

    fn has(&self, check: impl Fn(&ResourceKind) -> bool) -> bool {
        self.wanted.items().values().filter_map(|r| r.kind.as_ref()).any(check)
    }
}

/// Join, deploy, and see the container scheduled, addressed and reported back
/// to the Hub.
#[tokio::test]
async fn runs_a_cluster() {
    let fixture = Fixture::start().await;
    let replica = fixture.replica(Arc::new(Memory::default())).await;
    let joined = fixture.join_node(&replica, "n1").await;
    let mut agent = replica.agent("n1", &joined.api_key, &[]);
    fixture.deploy("api", 1).await;

    let placed = agent.container().await;
    assert_eq!((placed.status.node.as_str(), placed.owner.as_str()), ("n1", "deployment/api"));
    let pool: ipnet::Ipv4Net = "10.128.0.0/9".parse().unwrap();
    assert!(pool.contains(&placed.status.ipv4.parse::<std::net::Ipv4Addr>().unwrap()), "{placed:?}");
    let Some(ResourceKind::ClusterConfig(config)) = &agent.wanted.items()["cluster_config/eu"].kind else { panic!() };
    assert_eq!(config.backbone_ip, joined.backbone_ip);

    // The Hub sees the container and the status of its Deployment.
    let running = agent.report(&placed, ContainerPhase::Running);
    eventually("the deployment to be ready", async || {
        let d = fixture.admin.deployments.get_deployment(get("web", "api")).await.ok()?.into_owned();
        (d.status.ready_replicas == 1).then_some(())
    })
    .await;
    let name = &placed.meta.name;
    let c = fixture.hub_container(name).await.unwrap();
    assert!(c.status.phase == ContainerPhase::Running && c.status.node == "n1", "{c:?}");

    // A change that concerns nobody else also gets there.
    let mut noted = running.clone();
    noted.status.get_or_insert_default().message = "a note".into();
    agent.state.put(&object_key("containers", &noted.meta), resource(noted));
    eventually("the message", async || {
        (fixture.hub_container(name).await.ok()?.status.message == "a note").then_some(())
    })
    .await;

    logs(&fixture, &mut agent, name).await;
    ingress(&fixture, &replica).await;

    // Scaling down removes the container from the node and the Hub.
    let mut d = fixture.admin.deployments.get_deployment(get("web", "api")).await.unwrap().into_owned();
    d.replicas = 0;
    fixture.admin.deployments.update_deployment(d).await.unwrap();
    agent.until("the container to go", |a| a.containers().is_empty().then_some(())).await;
    eventually("the Hub to forget it", async || {
        fixture.hub_container(name).await.err().filter(|e| e.code == ErrorCode::NotFound)
    })
    .await;
}

/// A template that crashes goes away by itself; the old container stays.
#[tokio::test]
async fn a_broken_rollout_returns() {
    let fixture = Fixture::start().await;
    let replica = fixture.replica(Arc::new(Memory::default())).await;
    let joined = fixture.join_node(&replica, "n1").await;
    let mut agent = replica.agent("n1", &joined.api_key, &[]);
    fixture.deploy("api", 1).await;
    let good = agent.container().await;
    agent.report(&good, ContainerPhase::Running);
    let get_deployment =
        async || Some(fixture.admin.deployments.get_deployment(get("web", "api")).await.ok()?.into_owned());
    eventually("the rollout", async || get_deployment().await.filter(|d| d.history[0].worked)).await;

    let mut d = get_deployment().await.unwrap();
    d.template.get_or_insert_default().spec.get_or_insert_default().image = "broken".into();
    fixture.admin.deployments.update_deployment(d).await.unwrap();
    let find = |a: &Agent| a.containers().into_iter().find(|c| c.spec.image == "broken").cloned();
    let mut broken = agent.until("the new container", find).await;
    broken.status.get_or_insert_default().restarts = 3;
    agent.report(&broken, ContainerPhase::Backoff);
    agent.until("the return", |a| (a.containers().len() == 1).then_some(())).await;
    assert_eq!(agent.container().await.meta.name, good.meta.name);
    let d = eventually("the end of the rollout", async || {
        get_deployment().await.filter(|d| d.status.rollout == v1::RolloutState::Complete)
    })
    .await;
    assert_eq!((d.template.spec.image.as_str(), d.status.revision, d.status.rolled_back_from), ("nginx", 3, 2));
    let events = fixture.admin.events.list_events(v1::ListRequest::default()).await.unwrap().into_owned();
    assert!(events.items.iter().any(|e| e.reason == "RolledBack" && e.object == "deployment/api"), "{events:?}");
}

/// A container with a public port waits for a node that has a public address and
/// the label, and makes room for the one that replaces it.
#[tokio::test]
async fn opens_public_ports() {
    let probed = tokio::net::UdpSocket::bind(("127.0.0.1", atellar_topology::PROBE_PORT)).await.unwrap();
    let _echo = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut buf = [0; 64];
        while let Ok((n, from)) = probed.recv_from(&mut buf).await {
            let _ = probed.send_to(&buf[..n], from).await;
        }
    }));
    let fixture = Fixture::start().await;
    let replica = fixture.replica(Arc::new(Memory::default())).await;
    let mut agents = Vec::new();
    for node in ["n1", "n2"] {
        let joined = fixture.join_node(&replica, node).await;
        agents.push(replica.agent(node, &joined.api_key, &[]));
    }
    fixture.connected().await;
    let admin = &fixture.admin;
    let port = v1::PublicPort { port: 80, target_port: 8080, ..Default::default() };
    let spec = v1::ContainerSpec { image: "nginx".into(), public_ports: vec![port], ..Default::default() };
    let deployment = v1::Deployment {
        meta: meta("web", "proxy").into(),
        replicas: 1,
        template: v1::Template { spec: spec.into(), ..Default::default() }.into(),
        ..Default::default()
    };
    let request = v1::CreateDeploymentRequest { deployment: deployment.into(), ..Default::default() };
    let refused = admin.deployments.create_deployment(request.clone()).await.err().unwrap();
    assert_eq!(refused.code, ErrorCode::PermissionDenied);
    let mut web = admin.namespaces.get_namespace(get("", "web")).await.unwrap().into_owned();
    web.public_ports = vec![v1::PublicPort { port: 1, end_port: 99, ..Default::default() }];
    admin.namespaces.update_namespace(web).await.unwrap();
    admin.deployments.create_deployment(request).await.unwrap();

    let list = v1::ListRequest { namespace: "web".into(), ..Default::default() };
    eventually("the reason why it waits", async || {
        let found = admin.containers.list_containers(list.clone()).await.ok()?.into_owned().items;
        found.first()?.status.message.contains("need a node labeled atellar.io/public=true").then_some(())
    })
    .await;
    fixture.label("n2", [(v1::Node::PUBLIC_LABEL.to_owned(), "true".to_owned())].into_iter().collect()).await;
    // It learns whether it is public with the next heartbeat.
    eventually("the public address", async || {
        heartbeat(&agents[1].state, "n2");
        let node = admin.nodes.get_node(get("", "n2")).await.ok()?.into_owned();
        (node.status.public_ip == "127.0.0.1").then_some(())
    })
    .await;
    let old = agents[1].container().await;
    assert_eq!(old.status.public_addresses, ["127.0.0.1"]);
    agents[1].report(&old, ContainerPhase::Running);
    let proxy = async || Some(admin.deployments.get_deployment(get("web", "proxy")).await.ok()?.into_owned());
    let mut proxy =
        eventually("its address", async || proxy().await.filter(|d| d.status.public_addresses == ["127.0.0.1"])).await;

    proxy.template.get_or_insert_default().spec.get_or_insert_default().image = "nginx:2".into();
    admin.deployments.update_deployment(proxy).await.unwrap();
    let gone = |a: &Agent| a.containers().iter().all(|c| c.meta.name != old.meta.name).then_some(());
    agents[1].until("the end of the old container", gone).await;
    let new = agents[1].container().await;
    assert_eq!((new.spec.image.as_str(), new.status.node.as_str()), ("nginx:2", "n2"));
}

/// An AccessGrant reaches the nodes at once, and its end does, too.
#[tokio::test]
async fn grants_access_to_a_private_namespace() {
    let fixture = Fixture::start().await;
    let replica = fixture.replica(Arc::new(Memory::default())).await;
    let on = |node: &str| [("on".to_owned(), node.to_owned())].into_iter().collect::<buffa::Map<_, _>>();
    let mut agents = Vec::new();
    for node in ["n1", "n2"] {
        let joined = fixture.join_node(&replica, node).await;
        agents.push(replica.agent(node, &joined.api_key, &[]));
        fixture.label(node, on(node)).await;
    }
    let [source, target] = &mut agents[..] else { unreachable!() };
    fixture.connected().await;
    let admin = &fixture.admin;
    let private = v1::Namespace {
        meta: meta("", "cust").into(),
        network_type: v1::NetworkType::Private.into(),
        cidrs: vec!["10.128.0.0/16".into(), "fd12::/64".into()],
        service_cidrs: vec!["10.96.0.0/16".into(), "fd13::/112".into()],
        ..Default::default()
    };
    let request = v1::CreateNamespaceRequest { namespace: private.into(), ..Default::default() };
    admin.namespaces.create_namespace(request).await.unwrap();
    let labels = || [("app".to_owned(), "db".to_owned())].into_iter().collect::<buffa::Map<_, _>>();
    for (namespace, name, node) in [("web", "proxy", "n1"), ("cust", "db", "n2")] {
        let container = v1::Container {
            meta: v1::Meta { labels: labels(), ..meta(namespace, name) }.into(),
            spec: v1::ContainerSpec { image: "nginx".into(), ..Default::default() }.into(),
            placement: v1::Placement { node_selector: on(node), ..Default::default() }.into(),
            ..Default::default()
        };
        let request = v1::CreateContainerRequest { container: container.into(), ..Default::default() };
        admin.containers.create_container(request).await.unwrap();
    }
    let service = v1::Service {
        meta: meta("cust", "db").into(),
        selector: labels(),
        mode: v1::ServiceMode::Vip.into(),
        ports: vec![v1::ServicePort { port: 5432, ..Default::default() }],
        ..Default::default()
    };
    let request = v1::CreateServiceRequest { service: service.into(), ..Default::default() };
    admin.services.create_service(request).await.unwrap();
    for (agent, name) in [(&mut *source, "containers/web/proxy"), (&mut *target, "containers/cust/db")] {
        let placed = |a: &Agent| match &a.wanted.items().get(name)?.kind {
            Some(ResourceKind::Container(c)) if !c.status.ipv4.is_empty() => Some((**c).clone()),
            _ => None,
        };
        let c = agent.until("a container", placed).await;
        agent.report(&c, ContainerPhase::Running);
    }
    let mut dns = replica.workload("dns", &["dns_records"]);
    dns.until("the records", |w| w.has(|r| matches!(r, ResourceKind::DnsRecord(r) if r.name == "proxy"))).await;

    fn export(agent: &Agent) -> Option<v1::Export> {
        agent.wanted.items().values().find_map(|r| match &r.kind {
            Some(ResourceKind::Export(e)) => Some((**e).clone()),
            _ => None,
        })
    }
    fn granted(agent: &Agent) -> Option<v1::ServiceEntry> {
        match &agent.wanted.items().get("service_entries/cust/db/granted")?.kind {
            Some(ResourceKind::ServiceEntry(e)) => Some((**e).clone()),
            _ => None,
        }
    }
    let record = |r: &ResourceKind| matches!(r, ResourceKind::DnsRecord(r) if !r.sources.is_empty());
    assert!(export(target).is_none() && granted(source).is_none() && !dns.has(record));

    let grant = v1::AccessGrant {
        meta: meta("cust", "edge").into(),
        from_namespace: "web".into(),
        services: vec![v1::GrantedService { service: "db".into(), ..Default::default() }],
        ..Default::default()
    };
    let request = v1::CreateAccessGrantRequest { access_grant: grant.into(), ..Default::default() };
    let start = Instant::now();
    admin.access_grants.create_access_grant(request).await.unwrap();
    let export_at = target.until("the export", export).await;
    let ready = |a: &Agent| granted(a).filter(|e| !e.backends.is_empty());
    let entry = source.until("the Service", ready).await;
    let created = start.elapsed();
    dns.until("the granted name", |w| w.has(record)).await;
    let proxy = source.container().await;
    assert_eq!((entry.domain_id, &entry.backends[0].ipv4), (1, &export_at.alias_ipv4));
    assert_eq!(export_at.rules[0].sources, [proxy.status.ipv4.clone(), proxy.status.ipv6.clone()]);

    let request = v1::DeleteRequest { namespace: "cust".into(), name: "edge".into(), ..Default::default() };
    let start = Instant::now();
    admin.access_grants.delete_access_grant(request).await.unwrap();
    target.until("the export to go", |a| export(a).is_none().then_some(())).await;
    source.until("the Service to go", |a| granted(a).is_none().then_some(())).await;
    let deleted = start.elapsed();
    dns.until("the granted name to go", |w| !w.has(record)).await;
    println!("grant to nodes: created {created:?}, deleted {deleted:?}");
    assert!(created.max(deleted) < Duration::from_secs(1), "{created:?} {deleted:?}");
}

/// Log requests go to the agent of the container's node and the lines back.
async fn logs(fixture: &Fixture, agent: &mut Agent, name: &str) {
    let follow =
        |name: &str| v1::LogsRequest { namespace: "web".into(), name: name.into(), follow: true, ..Default::default() };
    let answer = async {
        let id = agent.until("a log request", |a| a.logs.first().map(|r| r.id.clone())).await;
        let line = v1::LogLine { text: "hello".into(), ..Default::default() };
        let data = v1::LogData { id: id.clone(), lines: vec![line], ..Default::default() };
        agent.peer.out.send(agent_message(data)).unwrap();
        id
    };
    let (lines, id) = tokio::join!(fixture.admin.containers.logs(follow(name)), answer);
    let mut lines = lines.unwrap();
    assert_eq!(lines.message().await.unwrap().unwrap().to_owned_message().text, "hello");
    drop(lines);
    agent.until("the cancellation", |a| a.logs.iter().any(|r| r.cancel && r.id == id).then_some(())).await;
}

/// The ingress gets its routes, takes the ACME lease of a host, and its
/// challenge and certificate come back through its feed.
async fn ingress(fixture: &Fixture, replica: &Replica) {
    const HOST: &str = "shop.example.com";
    let ingress = v1::Ingress {
        meta: meta("web", "site").into(),
        host: HOST.into(),
        service: "api".into(),
        service_port: 80,
        ..Default::default()
    };
    let request = v1::CreateIngressRequest { ingress: ingress.into(), ..Default::default() };
    fixture.admin.ingresses.create_ingress(request).await.unwrap();
    let mut workload = replica.workload("ingress", &["ingress_routes", "certificates", "acme_challenges"]);
    let route = |k: &ResourceKind| matches!(k, ResourceKind::IngressRoute(r) if r.host == HOST);
    workload.until("the route", |w| w.has(route)).await;

    workload.send(workload_message::Msg::CsrPem(atellar_pki::certificate_request().unwrap().csr_pem));
    workload.until("its certificate", |w| w.certificate.contains("BEGIN CERTIFICATE")).await;

    workload.send(workload_message::Msg::AcquireLease(HOST.into()));
    workload.until("the lease", |w| w.leases == [HOST]).await;
    for (node, want) in [("n2", false), ("n1", true)] {
        let request = v1::AcquireAcmeLeaseRequest { host: HOST.into(), node: node.into(), ..Default::default() };
        let lease = replica.manager.hub.acquire_acme_lease(request).await.unwrap().into_owned();
        assert_eq!(lease.granted, want, "{node}");
    }

    let challenge =
        |k: &ResourceKind| matches!(k, ResourceKind::AcmeChallenge(c) if c.key_authorization == "tok.thumb");
    workload.send(v1::AcmeChallenge {
        token: "tok".into(),
        key_authorization: "tok.thumb".into(),
        host: HOST.into(),
        ..Default::default()
    });
    workload.until("the challenge", |w| w.has(challenge)).await;
    workload.send(workload_message::Msg::DeleteAcmeChallenge("tok".into()));
    workload.until("the challenge to go", |w| !w.has(challenge)).await;

    let issued =
        Pki::default().issue(&atellar_pki::Identity::new(atellar_pki::Kind::Node, "eu", "n1").with_sans([HOST]));
    let certificate = v1::Certificate {
        host: HOST.into(),
        cert_pem: issued.cert_pem.clone(),
        key_pem: issued.key_pem.clone(),
        ..Default::default()
    };
    workload.send(certificate.clone());
    let stored = |k: &ResourceKind| matches!(k, ResourceKind::Certificate(c) if **c == certificate);
    workload.until("the certificate", |w| w.has(stored)).await;
    let site = fixture.admin.ingresses.get_ingress(get("web", "site")).await.unwrap().into_owned();
    assert!(site.status.certificate_ready, "{site:?}");
}

/// A node that goes silent loses its traffic within seconds, keeps it while a
/// peer speaks for it, and is back with its next ping. Its lease follows the
/// setting of the cluster.
#[tokio::test]
async fn silent_nodes() {
    let fixture = Fixture::start().await;
    let replica = fixture.replica(Arc::new(Memory::default())).await;
    let mut agents = Vec::new();
    for name in ["n1", "n2"] {
        let joined = fixture.join_node(&replica, name).await;
        agents.push(replica.agent(name, &joined.api_key, &[]));
    }
    let mut n2 = agents.pop().unwrap();
    let mut n1 = agents.pop().unwrap();
    assert_eq!((n1.lease(&[]).await, n2.lease(&[]).await), (60, 60));
    let mut cluster = fixture.admin.clusters.get_cluster(get("", "eu")).await.unwrap().into_owned();
    cluster.node_lost_seconds = 90;
    fixture.admin.clusters.update_cluster(cluster).await.unwrap();
    eventually("the longer lease", async || (n1.lease(&[]).await == 90 && n2.lease(&[]).await == 90).then_some(()))
        .await;

    let status = || replica.manager.cluster.get::<v1::Node>("", "n1").unwrap().status.clone();
    let start = std::time::Instant::now();
    let mut n1_state = async |n1: Option<&mut Agent>, peers: &[&str], state: NodeState, unreachable: bool| {
        let mut n1 = n1;
        eventually("the state of the node", async || {
            if let Some(n1) = &mut n1 {
                n1.lease(&[]).await;
            }
            n2.lease(peers).await;
            let now = status();
            (now.state == state && now.unreachable == unreachable && start.elapsed() > Duration::from_secs(17))
                .then_some(())
        })
        .await;
    };
    n1_state(Some(&mut n1), &[], NodeState::Ready, false).await;
    let silent = std::time::Instant::now();
    n1_state(None, &["n1"], NodeState::NotReady, false).await;
    n1_state(None, &[], NodeState::NotReady, true).await;
    assert!(silent.elapsed() < Duration::from_secs(12), "{:?}", silent.elapsed());
    n1_state(Some(&mut n1), &[], NodeState::Ready, false).await;
}

/// A Manager restarted without its database learns its nodes from the Hub and
/// its containers from the agents, and replaces nothing.
#[tokio::test]
async fn restarts_without_its_state() {
    let fixture = Fixture::start().await;
    let first = fixture.replica(Arc::new(Memory::default())).await;
    let token = fixture.join_node(&first, "n1").await.api_key;
    let mut agent = first.agent("n1", &token, &[]);
    fixture.deploy("api", 1).await;
    let placed = agent.container().await;
    let running = agent.report(&placed, ContainerPhase::Running);
    eventually("the Hub to see it run", async || {
        fixture.hub_container(&placed.meta.name).await.ok()?.status.ready.then_some(())
    })
    .await;
    drop((agent, first));

    let second = fixture.replica(Arc::new(Memory::default())).await;
    eventually("the node", async || second.manager.cluster.get::<v1::Node>("", "n1")).await;
    let mut agent = second.agent("n1", &token, &[running]);
    agent.until("the state", |a| a.wanted.synced().then_some(())).await;
    let kept: Vec<_> = agent.containers().iter().map(|c| (c.meta.name.clone(), c.status.ipv4.clone())).collect();
    assert_eq!(kept, [(placed.meta.name.clone(), placed.status.ipv4.clone())]);
    fixture.hub_container(&placed.meta.name).await.unwrap();
}

/// A node cannot get Secrets, identities or addresses by reporting containers
/// it was not given: not to a Manager that knows its containers, and not to one
/// that lost them.
#[tokio::test]
async fn ignores_invented_containers() {
    let fixture = Fixture::start().await;
    let first = fixture.replica(Arc::new(Memory::default())).await;
    let token = fixture.join_node(&first, "n1").await.api_key;
    let data = [("password".to_owned(), b"hunter2".to_vec())].into_iter().collect();
    let secret = v1::Secret { meta: meta("web", "db").into(), data, ..Default::default() };
    let request = v1::CreateSecretRequest { secret: secret.into(), ..Default::default() };
    fixture.admin.secrets.create_secret(request).await.unwrap();

    let source = Some(mount::Source::Secret(v1::KeyRef { name: "db".into(), ..Default::default() }.into()));
    let mounts = vec![v1::Mount { path: "/db".into(), source, ..Default::default() }];
    let spec = v1::ContainerSpec { image: "nginx".into(), role: "admin".into(), mounts, ..Default::default() };
    let status = v1::ContainerStatus {
        phase: ContainerPhase::Running.into(),
        ready: true,
        ipv4: "1.1.1.1".into(),
        ..Default::default()
    };
    let invented = v1::Container {
        meta: meta("web", "invented").into(),
        spec: spec.into(),
        status: status.into(),
        ..Default::default()
    };
    let nothing = async |replica: &Replica| {
        let mut agent = replica.agent("n1", &token, std::slice::from_ref(&invented));
        agent.until("the state", |a| a.wanted.synced().then_some(())).await;
        let secret = |k: &ResourceKind| matches!(k, ResourceKind::Secret(_));
        let secrets = agent.wanted.items().values().filter_map(|r| r.kind.as_ref()).any(secret);
        assert!(!secrets && agent.containers().is_empty(), "{:?}", agent.wanted.items().keys());
        assert!(replica.manager.cluster.get::<v1::Container>("web", "invented").is_none());
    };
    nothing(&first).await;
    drop(first);
    let second = fixture.replica(Arc::new(Memory::default())).await;
    eventually("the node", async || second.manager.cluster.get::<v1::Node>("", "n1")).await;
    nothing(&second).await;
}

/// A Job runs its containers one after the other; a standalone container
/// follows its changes and goes when it is deleted.
#[tokio::test]
async fn runs_jobs_and_standalone_containers() {
    let fixture = Fixture::start().await;
    let replica = fixture.replica(Arc::new(Memory::default())).await;
    let token = fixture.join_node(&replica, "n1").await.api_key;
    let mut agent = replica.agent("n1", &token, &[]);
    fixture.connected().await;
    let spec = |image: &str| v1::ContainerSpec { image: image.into(), ..Default::default() };
    let template = v1::Template { spec: spec("batch").into(), ..Default::default() };
    let job = v1::Job {
        meta: meta("web", "batch").into(),
        spec: v1::JobSpec { completions: 2, template: template.into(), ..Default::default() }.into(),
        ..Default::default()
    };
    let request = v1::CreateJobRequest { job: job.into(), ..Default::default() };
    fixture.admin.jobs.create_job(request).await.unwrap();
    let first = agent.container().await;
    agent.report(&first, ContainerPhase::Succeeded);
    let next = |a: &Agent| {
        let mut others = a.containers().into_iter().filter(|c| c.meta.name != first.meta.name);
        others.find(|c| !c.status.ipv4.is_empty()).cloned()
    };
    let second = agent.until("the second run", next).await;
    agent.report(&second, ContainerPhase::Succeeded);
    eventually("the job to succeed", async || {
        let status = fixture.admin.jobs.get_job(get("web", "batch")).await.ok()?.into_owned().status;
        (status.phase == v1::JobPhase::Succeeded && status.succeeded == 2).then_some(())
    })
    .await;

    let container = v1::Container { meta: meta("web", "alone").into(), spec: spec("a").into(), ..Default::default() };
    let request = v1::CreateContainerRequest { container: container.into(), ..Default::default() };
    fixture.admin.containers.create_container(request).await.unwrap();
    let runs = |image: &'static str| {
        move |a: &Agent| {
            let alone = a.containers().into_iter().find(|c| c.meta.name == "alone" && c.spec.image == image);
            alone.map(|c| c.status.ipv4.clone()).filter(|ip| !ip.is_empty())
        }
    };
    let address = agent.until("the container", runs("a")).await;
    let updated = eventually("the update", async || {
        let mut current = fixture.hub_container("alone").await.ok()?;
        current.spec.get_or_insert_default().image = "b".into();
        Some(fixture.admin.containers.update_container(current).await.ok()?.into_owned())
    })
    .await;
    assert_eq!(updated.spec.image, "b");
    assert_eq!(agent.until("the new image", runs("b")).await, address);
    let request = v1::DeleteRequest { namespace: "web".into(), name: "alone".into(), ..Default::default() };
    fixture.admin.containers.delete_container(request).await.unwrap();
    let gone = |a: &Agent| a.containers().iter().all(|c| c.meta.name != "alone").then_some(());
    agent.until("the container to go", gone).await;
}

/// Deleting a node in the Hub ends its stream, revokes its token and moves its
/// containers.
#[tokio::test]
async fn removes_deleted_nodes() {
    let fixture = Fixture::start().await;
    let replica = fixture.replica(Arc::new(Memory::default())).await;
    let token = fixture.join_node(&replica, "n1").await.api_key;
    let mut agent = replica.agent("n1", &token, &[]);
    fixture.deploy("api", 1).await;
    let old = agent.container().await;
    let other = fixture.join_node(&replica, "n2").await.api_key;
    let mut other = replica.agent("n2", &other, &[]);
    other.until("its state", |a| a.wanted.synced().then_some(())).await;

    let request = v1::DeleteRequest { name: "n1".into(), ..Default::default() };
    fixture.admin.nodes.delete_node(request).await.unwrap();
    let _ = agent.peer.end().await;
    let err = replica.agent("n1", &token, &[]).peer.end().await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Unauthenticated);
    let new = other.container().await;
    assert!(new.status.node == "n2" && new.meta.name != old.meta.name, "{new:?}");
}

/// Every call that is not allowed, by a workload, a node and a stranger.
#[tokio::test]
async fn refuses_strangers() {
    let fixture = Fixture::start().await;
    let replica = fixture.replica(Arc::new(Memory::default())).await;
    let node = fixture.join_node(&replica, "n1").await.api_key;
    let key = &fixture.credentials.cluster_key;
    let now = SystemTime::now();
    let sign = |key: &[u8], ty, name: &str, cluster: &str| atellar_auth::sign(key, ty, name, cluster, now);
    for (name, token, code) in [
        ("another key", sign(b"other", SubjectType::Node, "n1", "eu"), ErrorCode::Unauthenticated),
        ("another cluster", sign(key, SubjectType::Node, "n1", "us"), ErrorCode::Unauthenticated),
        ("an unknown node", sign(key, SubjectType::Node, "n9", "eu"), ErrorCode::Unauthenticated),
        ("a user", sign(key, SubjectType::User, "n1", "eu"), ErrorCode::Unauthenticated),
        ("a workload", sign(key, SubjectType::Workload, "dns", "eu"), ErrorCode::PermissionDenied),
    ] {
        assert_eq!(replica.agent("n1", &token, &[]).peer.end().await.unwrap_err().code, code, "{name}");
    }
    let renew = |node: &str| v1::RenewNodeRequest {
        node: node.into(),
        csr_pem: atellar_pki::certificate_request().unwrap().csr_pem,
        ..Default::default()
    };
    let err = replica.client(&node).renew_node(renew("n2")).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::PermissionDenied);
    let renewed = replica.client(&node).renew_node(renew("n1")).await.unwrap().into_owned();
    assert!(!renewed.api_key.is_empty() && !renewed.cert_pem.is_empty());

    let err = replica.workload("dns", &["ingress_routes"]).peer.end().await.unwrap_err();
    assert_eq!(err.message.as_deref(), Some("dns may not subscribe to \"ingress_routes\""));
    let mut dns = replica.workload("dns", &["dns_records"]);
    dns.send(workload_message::Msg::AcquireLease("host".into()));
    let err = dns.peer.end().await.unwrap_err();
    assert_eq!(err.message.as_deref(), Some("dns may only request its certificate"));
}

#[tokio::test]
async fn strangers_cannot_fill_the_memory() {
    let fixture = Fixture::start().await;
    let replica = fixture.replica(Arc::new(Memory::default())).await;
    let request = v1::RegisterNodeRequest { token: "x".repeat(1 << 20), ..Default::default() };
    let err = replica.client("").register_node(request).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::ResourceExhausted);
}

#[tokio::test]
async fn standbys_name_the_leader() {
    let fixture = Fixture::start().await;
    let store: Arc<dyn Store> = Arc::new(Memory::default());
    let ttl = Duration::from_secs(4);
    store.acquire_lease("manager", "leader:7441", ttl).await.unwrap();
    let replica = fixture.replica(store.clone()).await;
    let named = eventually("the redirect", async || {
        let err = replica.client("").register_node(v1::RegisterNodeRequest::default()).await.unwrap_err();
        leader(&err).map(str::to_owned)
    });
    assert_eq!(named.await, "leader:7441");
    let mut dns = replica.workload("dns", &["dns_records"]);
    assert_eq!(leader(&dns.peer.end().await.unwrap_err()), Some("leader:7441"));

    // It takes over when the lease ends.
    let mut dns = eventually("the takeover", async || {
        replica.manager.check_leader().is_ok().then(|| replica.workload("dns", &["dns_records"]))
    })
    .await;
    dns.until("its state", |w| w.wanted.synced()).await;
}

#[tokio::test(start_paused = true)]
async fn ends_without_the_lease() {
    let pki = Pki::default();
    let issued = pki.issue(&atellar_pki::Identity::new(atellar_pki::Kind::Manager, "eu", "manager"));
    let credentials = Credentials {
        hub: "127.0.0.1:1".into(),
        cluster: "eu".into(),
        ca_pem: pki.ca.pem().to_owned(),
        cert_pem: issued.cert_pem,
        key_pem: issued.key_pem,
        ..Default::default()
    };
    let store: Arc<dyn Store> = Arc::new(Memory::default());
    store.acquire_lease("manager", "other:7441", Duration::from_secs(3600)).await.unwrap();
    let manager =
        Manager::new(credentials, PathBuf::new(), "me:7441".into(), store, &CancellationToken::new()).unwrap();
    assert_eq!(manager.keep_lease().await.unwrap_err().to_string(), "lost the leader lease");
}

/// Streams that never end by themselves do not hold up a shutdown.
#[tokio::test]
async fn stops_at_once() {
    let fixture = Fixture::start().await;
    let mut replica = fixture.replica(Arc::new(Memory::default())).await;
    let token = fixture.join_node(&replica, "n1").await.api_key;
    let mut agent = replica.agent("n1", &token, &[]);
    agent.until("its state", |a| a.wanted.synced().then_some(())).await;
    replica.shutdown.cancel();
    let stopped = timeout(Duration::from_secs(4), &mut replica.task).await;
    stopped.expect("the streams were not closed").unwrap().unwrap();
}
