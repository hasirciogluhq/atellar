//! The agent with a runtime and a network in memory.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::slice::from_ref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use atellar_api::{ResourceKind, resource, v1};
use atellar_backbone::{Answer, Standing};
use atellar_origin::Route;
use atellar_pki::testing::Pki;
use atellar_pki::{Identity, Kind};
use atellar_runtime::{Exit, Info, Spec, State, Task};
use atellar_stream::object_key;
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use v1::__buffa::oneof::{agent_message, env_var, mount, probe};
use v1::ContainerPhase as Phase;

use crate::container::{Dirs, KEY_LABEL, Node, Runtime};
use crate::credentials::Credentials;
use crate::desired::{self, Assignment, runtime_id, spec_path, veth_name};
use crate::manager::Manager;
use crate::network::{Attachment, Network};
use crate::reconcile::{Containers, Reconciler};

pub fn namespace() -> v1::Namespace {
    v1::Namespace {
        meta: v1::Meta { name: "web".into(), ..Default::default() }.into(),
        namespace_id: 7,
        network_type: v1::NetworkType::Default.into(),
        ..Default::default()
    }
}

pub fn container(name: &str) -> v1::Container {
    v1::Container {
        meta: v1::Meta { name: name.into(), namespace: "web".into(), ..Default::default() }.into(),
        spec: v1::ContainerSpec { image: "nginx".into(), ..Default::default() }.into(),
        status: v1::ContainerStatus { ipv4: "10.128.0.5".into(), ipv6: "fd00::5".into(), ..Default::default() }.into(),
        ..Default::default()
    }
}

pub fn assignment(container: v1::Container) -> Assignment {
    Assignment { container, namespace: namespace() }
}

/// The entries of an API map.
pub fn map<M: FromIterator<(String, V)>, V, const N: usize>(entries: [(&str, V); N]) -> M {
    entries.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

/// `container` with a changed spec.
fn with(name: &str, change: impl FnOnce(&mut v1::ContainerSpec)) -> v1::Container {
    let mut c = container(name);
    change(c.spec.get_or_insert_default());
    c
}

type Exec = dyn Fn(&[String]) -> Result<i32> + Send;

/// containerd in memory.
pub struct FakeRuntime {
    pub exec: Mutex<Box<Exec>>,
    containers: Mutex<BTreeMap<String, Info>>,
    specs: Mutex<BTreeMap<String, Spec>>,
    /// The calls that change something, as "<call> <id>".
    calls: Mutex<Vec<String>>,
    /// Images whose pull does not end now.
    slow: Mutex<HashSet<String>>,
    /// Images whose pull fails now.
    missing: Mutex<HashSet<String>>,
    exits: Mutex<Containers>,
}

impl Default for FakeRuntime {
    fn default() -> Self {
        Self {
            exec: Mutex::new(Box::new(|_| Ok(0))),
            containers: Mutex::default(),
            specs: Mutex::default(),
            calls: Mutex::default(),
            slow: Mutex::default(),
            missing: Mutex::default(),
            exits: Mutex::default(),
        }
    }
}

impl FakeRuntime {
    /// Adds a container of an earlier agent.
    fn insert(&self, name: &str, state: State) {
        let id = format!("web_{name}");
        let info = Info {
            id: id.clone(),
            labels: [(KEY_LABEL.to_owned(), format!("web/{name}"))].into(),
            image_digest: "sha256:0".into(),
            started_at: Some(SystemTime::now()),
            state,
        };
        self.containers.lock().unwrap().insert(id, info);
    }

    fn call(&self, call: &str, id: &str) {
        self.calls.lock().unwrap().push(format!("{call} {id}"));
    }

    fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut self.calls.lock().unwrap())
    }

    fn running(&self) -> Vec<String> {
        let containers = self.containers.lock().unwrap();
        containers.values().filter(|c| matches!(c.state, State::Running(_))).map(|c| c.id.clone()).collect()
    }

    /// Ends a container's task like its process exiting.
    fn exit(&self, id: &str, code: i32) {
        let at = SystemTime::now();
        if let Some(info) = self.containers.lock().unwrap().get_mut(id)
            && matches!(info.state, State::Running(_))
        {
            info.state = State::Exited { code, at };
            self.exits.lock().unwrap().exit(Exit { id: id.into(), code, at });
        }
    }
}

#[async_trait]
impl Runtime for FakeRuntime {
    async fn pull(&self, image: &str) -> Result<String> {
        while self.slow.lock().unwrap().contains(image) {
            sleep(Duration::from_secs(1)).await;
        }
        if self.missing.lock().unwrap().contains(image) {
            bail!("not found");
        }
        Ok("sha256:1".into())
    }

    async fn create(&self, spec: &Spec) -> Result<Task> {
        self.call("create", &spec.id);
        let task = Task { pid: 1, cgroup_id: 1 };
        let mut containers = self.containers.lock().unwrap();
        if containers.contains_key(&spec.id) {
            bail!("{} exists", spec.id);
        }
        let info = Info {
            id: spec.id.clone(),
            labels: spec.labels.clone(),
            image_digest: "sha256:1".into(),
            started_at: None,
            state: State::Created,
        };
        containers.insert(spec.id.clone(), info);
        self.specs.lock().unwrap().insert(spec.id.clone(), spec.clone());
        Ok(task)
    }

    async fn restart(&self, id: &str) -> Result<Task> {
        self.call("restart", id);
        let mut containers = self.containers.lock().unwrap();
        let info = containers.get_mut(id).context("no such container")?;
        if matches!(info.state, State::Running(_)) {
            bail!("{id} runs");
        }
        info.state = State::Created;
        Ok(Task { pid: 2, cgroup_id: 2 })
    }

    async fn start(&self, id: &str) -> Result<()> {
        let mut containers = self.containers.lock().unwrap();
        let info = containers.get_mut(id).context("no such container")?;
        info.state = State::Running(Task { pid: 1, cgroup_id: 1 });
        info.started_at = Some(SystemTime::now());
        Ok(())
    }

    /// Like containerd it may not report this exit as an event.
    async fn stop(&self, id: &str, _: Duration) -> Result<Option<Exit>> {
        let mut containers = self.containers.lock().unwrap();
        let state = containers.get_mut(id).map(|info| std::mem::replace(&mut info.state, State::NoTask));
        let running = matches!(state, Some(State::Running(_)));
        Ok(running.then(|| Exit { id: id.into(), code: 137, at: SystemTime::now() }))
    }

    async fn delete(&self, id: &str) -> Result<()> {
        if self.containers.lock().unwrap().remove(id).is_some() {
            self.call("delete", id);
        }
        Ok(())
    }

    async fn list(&self) -> Result<Vec<Info>> {
        Ok(self.containers.lock().unwrap().values().cloned().collect())
    }

    async fn exec(&self, _: &str, command: &[String], _: Duration) -> Result<i32> {
        self.exec.lock().unwrap()(command)
    }
}

/// Records what the agent asks of the data plane.
#[derive(Default)]
struct FakeNetwork {
    /// Tells that somebody changed the network.
    altered: Notify,
    repairs: Mutex<Vec<tokio::time::Instant>>,
    attached: Mutex<HashSet<String>>,
    applied: Mutex<Vec<desired::Network>>,
    /// How many calls of `detach` fail.
    failures: Mutex<u32>,
}

impl FakeNetwork {
    fn last(&self) -> desired::Network {
        self.applied.lock().unwrap().last().cloned().unwrap_or_default()
    }
}

#[async_trait]
impl Network for FakeNetwork {
    async fn attach(&self, assignment: &Assignment, _: bool) -> Result<Attachment> {
        let id = assignment.id();
        self.attached.lock().unwrap().insert(id.clone());
        let route = Route::Domain { vrf: "atl-d1".into(), zone: 1 };
        Ok(Attachment { netns: PathBuf::from("/run/netns").join(id), route })
    }

    async fn detach(&self, id: &str) -> Result<()> {
        let mut failures = self.failures.lock().unwrap();
        if *failures > 0 {
            *failures -= 1;
            bail!("busy");
        }
        self.attached.lock().unwrap().remove(id);
        Ok(())
    }

    async fn cgroup(&self, _: u64, _: u64, _: Option<u32>) -> Result<()> {
        Ok(())
    }

    async fn apply(&self, wanted: &desired::Network, repair: bool) -> Result<()> {
        self.applied.lock().unwrap().push(wanted.clone());
        if repair {
            self.repairs.lock().unwrap().push(tokio::time::Instant::now());
        }
        Ok(())
    }

    async fn altered(&self) -> String {
        self.altered.notified().await;
        "a route".into()
    }

    async fn health(&self) -> Vec<v1::PeerState> {
        Vec::new()
    }

    fn consult(&self, _: Standing, _: Option<bool>) -> (HashMap<String, Answer>, Vec<String>) {
        Default::default()
    }
}

/// An agent without its stream to the Manager; [`Agent::desire`] stands in for it.
struct Agent {
    dir: Arc<TempDir>,
    runtime: Arc<FakeRuntime>,
    network: Arc<FakeNetwork>,
    node: Arc<Node>,
    manager: Arc<Manager>,
    messages: mpsc::Receiver<v1::AgentMessage>,
    shutdown: CancellationToken,
    task: AbortOnDropHandle<()>,
    /// The Manager does not renew the lease.
    cut_off: Arc<AtomicBool>,
    _lease: [AbortOnDropHandle<()>; 2],
}

impl Agent {
    async fn start() -> Self {
        Self::restart(Arc::new(tempfile::tempdir().unwrap()), Arc::default()).await
    }

    /// Starts an agent next to what an earlier one left.
    async fn restart(dir: Arc<TempDir>, runtime: Arc<FakeRuntime>) -> Self {
        Self::launch(dir, runtime, false).await
    }

    async fn launch(dir: Arc<TempDir>, runtime: Arc<FakeRuntime>, cut_off: bool) -> Self {
        let credentials = Credentials { managers: vec!["m:1".into()], node: "n1".into(), ..Default::default() };
        let key_pair = Pki::default().key_pair(&Identity::new(Kind::Node, "eu", "n1"));
        let (_, queued) = mpsc::channel(1);
        let path = |name: &str| dir.path().join(name);
        let manager = Arc::new(Manager::new(credentials, path("agent.json"), path("log"), key_pair, queued));
        let network = Arc::new(FakeNetwork::default());
        let (tx, messages) = mpsc::channel(16);
        let node = Node {
            name: "n1".into(),
            dirs: Dirs { log: path("log"), run: path("run"), state: path("state") },
            dns_domain: "atellar.internal".into(),
            runtime: runtime.clone(),
            network: network.clone(),
            state: manager.state.clone(),
            messages: tx,
            data: watch::Sender::default(),
            images: watch::Sender::default(),
        };
        let node = Arc::new(node);
        let mut reconciler = Reconciler::new(node.clone(), manager.clone());
        *runtime.exits.lock().unwrap() = reconciler.containers.clone();
        reconciler.restore().await.unwrap();
        let shutdown = CancellationToken::new();
        let cut_off = Arc::new(AtomicBool::new(cut_off));
        let (granting, keeping, cut) = (manager.clone(), manager.clone(), cut_off.clone());
        let grant = async move {
            loop {
                if !cut.load(Ordering::Relaxed) {
                    granting.granted(tokio::time::Instant::now(), &[], Duration::from_secs(60));
                }
                sleep(Duration::from_secs(1)).await;
            }
        };
        let kept = node.clone();
        let keep = async move { keeping.keep_lease(&kept).await };
        let lease = [AbortOnDropHandle::new(tokio::spawn(grant)), AbortOnDropHandle::new(tokio::spawn(keep))];
        let task = AbortOnDropHandle::new(tokio::spawn(reconciler.run(shutdown.clone())));
        Self { dir, runtime, network, node, manager, messages, shutdown, task, cut_off, _lease: lease }
    }

    /// Hands the agent a complete desired state, as a Manager's snapshot does.
    fn desire(&self, containers: &[v1::Container]) {
        self.desire_with(containers, &[]);
    }

    fn desire_with(&self, containers: &[v1::Container], others: &[(&str, v1::Resource)]) {
        let put = |key: String, r: v1::Resource| v1::Change { key, put: r.into(), ..Default::default() };
        let mut changes = vec![put("namespaces//web".into(), resource(namespace()))];
        changes.extend(containers.iter().map(|c| put(object_key("containers", &c.meta), resource(c.clone()))));
        changes.extend(others.iter().map(|(key, r)| put((*key).into(), r.clone())));
        changes.push(v1::Change { synced: true, ..Default::default() });
        self.manager.start_snapshot();
        self.manager.apply(v1::Changes { changes, ..Default::default() });
    }

    fn status(&self, name: &str) -> Option<v1::ContainerStatus> {
        let reported = self.manager.state.get(&format!("containers/web/{name}"))?;
        let Some(ResourceKind::Container(c)) = &reported.kind else { panic!("{reported:?}") };
        c.status.as_option().cloned()
    }

    async fn phase(&self, name: &str, phase: Phase) -> v1::ContainerStatus {
        until(&format!("{name} {phase:?}"), || self.status(name).filter(|s| s.phase == phase)).await
    }

    fn file(&self, path: &str) -> PathBuf {
        self.dir.path().join(path)
    }

    /// Ends the agent like a signal does.
    async fn stop(mut self) -> (Arc<TempDir>, Arc<FakeRuntime>) {
        self.shutdown.cancel();
        timeout(Duration::from_secs(1), &mut self.task).await.expect("the agent does not end").unwrap();
        (self.dir.clone(), self.runtime.clone())
    }
}

/// Waits for `check` to give something.
async fn until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let wait = async {
        loop {
            if let Some(got) = check() {
                return got;
            }
            sleep(Duration::from_millis(1)).await;
        }
    };
    timeout(Duration::from_secs(3600), wait).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

/// The seconds since `start`, rounded.
fn seconds(start: tokio::time::Instant) -> u64 {
    start.elapsed().as_secs_f64().round() as u64
}

#[tokio::test(start_paused = true)]
async fn lifecycle() {
    let agent = Agent::start().await;
    // Nothing is touched before the first complete state.
    sleep(Duration::from_secs(60)).await;
    assert!(agent.network.applied.lock().unwrap().is_empty() && agent.status("api").is_none());

    agent.desire(&[container("api")]);
    let start = tokio::time::Instant::now();
    let status = agent.phase("api", Phase::Running).await;
    assert_eq!(seconds(start), 0, "it does not wait for the tick");
    assert!(status.ready && status.start_time.is_set(), "{status:?}");
    assert_eq!((status.image_digest.as_str(), status.ipv4.as_str()), ("sha256:1", "10.128.0.5"));
    let applied = until("network", || Some(agent.network.last()).filter(|n| !n.veths.is_empty())).await;
    assert_eq!(applied.veths, [veth_name("web_api")].into());
    assert_eq!(applied.namespaces.keys().collect::<Vec<_>>(), [&7]);
    assert!(agent.file("state/containers/web_api.json").exists());
    let spec = agent.runtime.specs.lock().unwrap()["web_api"].clone();
    assert_eq!(spec.netns.unwrap().to_str(), Some("/run/netns/web_api"));
    assert_eq!(spec.log_path, agent.file("log/web/api.log"));
    let targets: Vec<_> = spec.mounts.iter().map(|m| m.target.to_str().unwrap()).collect();
    assert_eq!(targets, ["/etc/resolv.conf", "/etc/hosts"]);
    assert_eq!(
        fs::read_to_string(&spec.mounts[0].source).unwrap(),
        "nameserver 169.254.1.53\nnameserver fd00:a7e1::53\nsearch atellar.internal\noptions ndots:2\n"
    );
    assert_eq!(
        fs::read_to_string(&spec.mounts[1].source).unwrap(),
        "127.0.0.1 localhost\n::1 localhost\n10.128.0.5 api\n"
    );

    // The first crash restarts it at once, the second after a delay.
    agent.runtime.exit("web_api", 1);
    until("the restart", || agent.status("api").filter(|s| s.restarts == 1 && s.ready)).await;
    assert_eq!(seconds(start), 0);
    agent.runtime.exit("web_api", 1);
    let status = agent.phase("api", Phase::Backoff).await;
    assert_eq!((status.message.as_str(), status.ready), ("exited with code 1, restarting in 1s", false));
    let status = agent.phase("api", Phase::Running).await;
    assert_eq!((status.restarts, status.exit_code, status.ready), (2, 1, true));
    assert_eq!(seconds(start), 1);
    assert_eq!(agent.runtime.take_calls(), ["create web_api", "restart web_api", "restart web_api"]);

    // Labels do not replace the container but are reported and saved.
    let mut labeled = container("api");
    labeled.meta.get_or_insert_default().labels = map([("a", "b".into())]);
    agent.desire(&[labeled]);
    until("labels", || {
        let reported = agent.manager.state.get("containers/web/api")?;
        let Some(ResourceKind::Container(c)) = &reported.kind else { return None };
        (c.meta.labels.len() == 1 && c.status.restarts == 2).then_some(())
    })
    .await;
    assert_eq!(agent.runtime.take_calls(), [""; 0]);
    let saved = Assignment::load(&agent.file("state"), "web_api").unwrap();
    assert_eq!(saved.container.meta.labels.len(), 1);

    // A new spec does.
    agent.desire(&[with("api", |spec| spec.image = "nginx:2".into())]);
    until("the new image", || {
        (agent.runtime.running().len() == 1 && agent.runtime.calls.lock().unwrap().len() == 2).then_some(())
    })
    .await;
    assert_eq!(agent.runtime.take_calls(), ["delete web_api", "create web_api"]);
    assert_eq!(agent.runtime.specs.lock().unwrap()["web_api"].image, "nginx:2");

    // Removal takes away everything, also when a step fails at first. The
    // container keeps its interface until it is gone.
    *agent.network.failures.lock().unwrap() = 2;
    agent.desire(&[]);
    sleep(Duration::from_secs(1)).await;
    assert_eq!(agent.network.last().veths.len(), 1);
    until("removal", || agent.status("api").is_none().then_some(())).await;
    assert!(agent.runtime.running().is_empty() && agent.network.attached.lock().unwrap().is_empty());
    assert!(!agent.file("state/containers/web_api.json").exists() && !agent.file("run/containers/web_api").exists());
    until("network", || agent.network.last().veths.is_empty().then_some(())).await;
}

#[tokio::test(start_paused = true)]
async fn restart_policies() {
    use v1::RestartPolicy as Policy;
    for (policy, code, want, restarted) in [
        (Policy::No, 0, Phase::Succeeded, false),
        (Policy::No, 3, Phase::Failed, false),
        (Policy::OnFailure, 0, Phase::Succeeded, false),
        (Policy::OnFailure, 1, Phase::Running, true),
        (Policy::Always, 0, Phase::Running, true),
    ] {
        let agent = Agent::start().await;
        agent.desire(&[with("job", |spec| spec.restart_policy = policy.into())]);
        agent.phase("job", Phase::Running).await;
        agent.runtime.exit("web_job", code);
        let ended = || agent.status("job").filter(|s| s.phase == want && s.finish_time.is_set());
        let status = until("the exit", ended).await;
        assert_eq!((status.exit_code, status.finish_time.is_set()), (code, true), "{policy:?} {code}");
        sleep(Duration::from_secs(60)).await;
        assert_eq!(!agent.runtime.running().is_empty(), restarted, "{policy:?} {code}");
    }
}

/// An agent that restarts takes over what runs without touching it, before and
/// after it reaches the Manager.
#[tokio::test(start_paused = true)]
async fn takes_over() {
    let agent = Agent::start().await;
    let ready = v1::Probe {
        handler: Some(probe::Handler::Exec(v1::ExecAction { command: vec!["x".into()], ..Default::default() }.into())),
        ..Default::default()
    };
    let probed = with("probed", |spec| spec.readiness_probe = ready.into());
    let job = with("job", |spec| spec.restart_policy = v1::RestartPolicy::No.into());
    let wanted = [container("api"), container("gone"), container("crashed"), probed, job];
    agent.desire(&wanted);
    for c in &wanted {
        agent.phase(&c.meta.name, Phase::Running).await;
    }
    agent.runtime.exit("web_job", 0);
    agent.phase("job", Phase::Succeeded).await;
    let (dir, runtime) = agent.stop().await;
    assert_eq!(runtime.running().len(), 4, "stopping the agent stops nothing");
    runtime.insert("old", State::Running(Task { pid: 9, cgroup_id: 9 }));
    runtime.exit("web_crashed", 1);
    runtime.take_calls();

    let agent = Agent::restart(dir, runtime).await;
    // The first snapshot to the Manager says what runs.
    for name in ["api", "gone", "probed"] {
        let status = agent.status(name).unwrap();
        assert!(status.phase == Phase::Running && status.ready && status.start_time.is_set(), "{name}: {status:?}");
    }
    assert_eq!(agent.phase("job", Phase::Succeeded).await.exit_code, 0);
    agent.phase("crashed", Phase::Running).await;
    sleep(Duration::from_secs(60)).await;
    assert_eq!(agent.runtime.take_calls(), ["delete web_crashed", "create web_crashed"]);
    assert!(agent.runtime.running().contains(&"web_old".into()), "removed before the Manager was asked");
    assert!(agent.network.applied.lock().unwrap().is_empty(), "the network changed before the Manager was asked");

    agent.desire(&wanted.clone().into_iter().filter(|c| c.meta.name != "gone").collect::<Vec<_>>());
    until("removal", || (agent.runtime.calls.lock().unwrap().len() == 2).then_some(())).await;
    sleep(Duration::from_secs(60)).await;
    let mut calls = agent.runtime.take_calls();
    calls.sort();
    assert_eq!(calls, ["delete web_gone", "delete web_old"]);
    // It is supervised as before.
    agent.runtime.exit("web_api", 1);
    until("the restart", || agent.status("api").filter(|s| s.restarts == 1 && s.ready)).await;
}

/// A container that was not ready is found out by its first probe.
#[tokio::test(start_paused = true)]
async fn takes_over_unready_containers() {
    let (dir, runtime) = (Arc::new(tempfile::tempdir().unwrap()), Arc::new(FakeRuntime::default()));
    let exec = v1::ExecAction { command: vec!["x".into()], ..Default::default() };
    let ready = v1::Probe { handler: Some(exec.into()), ..Default::default() };
    let api = with("api", |spec| spec.readiness_probe = ready.into());
    assignment(api).save(&dir.path().join("state")).unwrap();
    runtime.insert("api", State::Running(Task { pid: 9, cgroup_id: 9 }));
    *runtime.exec.lock().unwrap() = Box::new(|_| Ok(1));
    let agent = Agent::restart(dir, runtime).await;
    let start = tokio::time::Instant::now();
    until("unready", || (!agent.status("api")?.ready).then_some(())).await;
    assert_eq!(seconds(start), 0);
}

/// Cut off from the Manager and its peers, the node stops what the Manager
/// starts elsewhere, not what stays, and starts it again afterwards. An agent
/// that restarts goes on counting.
#[tokio::test(start_paused = true)]
async fn fences() {
    let db = v1::Container { failure_policy: v1::FailurePolicy::Stay.into(), ..container("db") };
    let wanted = [container("api"), db];
    for restarts in [false, true] {
        let mut agent = Agent::start().await;
        agent.desire(&wanted);
        agent.phase("api", Phase::Running).await;
        agent.phase("db", Phase::Running).await;
        let start = tokio::time::Instant::now();
        agent.cut_off.store(true, Ordering::Relaxed);
        sleep(Duration::from_secs(30)).await;
        if restarts {
            let (dir, runtime) = agent.stop().await;
            agent = Agent::launch(dir, runtime, true).await;
        }
        until("fencing", || (agent.runtime.running() == ["web_db"]).then_some(())).await;
        assert!((39..=41).contains(&seconds(start)), "{}", seconds(start));
        agent.cut_off.store(false, Ordering::Relaxed);
        if restarts {
            // Only the Manager knows whether it runs elsewhere now.
            sleep(Duration::from_secs(60)).await;
            assert_eq!(agent.runtime.running(), ["web_db"]);
            agent.desire(&wanted);
        }
        agent.phase("api", Phase::Running).await;
    }
}

/// What somebody changes in the network is set right at once and once more, not
/// with the next resync; without a change that is every 30 s.
#[tokio::test(start_paused = true)]
async fn repairs_the_network() {
    let agent = Agent::start().await;
    agent.desire(&[container("api")]);
    until("the network", || (agent.network.last().veths.len() == 1).then_some(())).await;
    let repairs = || agent.network.repairs.lock().unwrap().clone();
    sleep(Duration::from_secs(7)).await;
    let before = repairs().len();
    let start = tokio::time::Instant::now();
    agent.network.altered.notify_one();
    sleep(Duration::from_secs(10)).await;
    let after: Vec<_> = repairs()[before..].iter().map(|at| (*at - start).as_secs()).collect();
    assert_eq!(after, [0, 1]);
    sleep(Duration::from_secs(60)).await;
    assert_eq!(repairs().len(), before + 4);
}

/// A slow pull delays nothing else and stops at once when it is not wanted.
#[tokio::test(start_paused = true)]
async fn slow_pulls() {
    let agent = Agent::start().await;
    let slow = with("slow", |spec| spec.image = "slow".into());
    agent.runtime.slow.lock().unwrap().insert("slow".into());
    agent.desire(from_ref(&slow));
    until("pulling", || agent.status("slow").filter(|s| s.message == "pulling slow")).await;
    let start = tokio::time::Instant::now();
    agent.desire(&[slow, container("api")]);
    agent.phase("api", Phase::Running).await;
    until("network", || (agent.network.last().veths.len() == 2).then_some(())).await;
    agent.desire(&[container("api")]);
    until("removal", || agent.status("slow").is_none().then_some(())).await;
    assert_eq!(seconds(start), 0);
}

/// A container starts as soon as its image is there.
#[tokio::test(start_paused = true)]
async fn missing_images() {
    let agent = Agent::start().await;
    agent.runtime.missing.lock().unwrap().insert("nginx".into());
    agent.desire(&[container("api")]);
    until("the error", || agent.status("api").filter(|s| s.message == "pull nginx: not found")).await;
    let start = tokio::time::Instant::now();
    agent.runtime.missing.lock().unwrap().clear();
    agent.node.images.send_replace(());
    agent.phase("api", Phase::Running).await;
    assert_eq!(seconds(start), 0);
}

/// A container waits for its Config, gets it at once and sees its updates.
#[tokio::test(start_paused = true)]
async fn configs() {
    let agent = Agent::start().await;
    let reference = || Box::new(v1::KeyRef { name: "app".into(), ..Default::default() });
    let api = with("api", |spec| {
        let env = v1::EnvVar { source: Some(env_var::Source::Config(reference())), ..Default::default() };
        let source = Some(mount::Source::Config(reference()));
        let mount = v1::Mount { path: "/etc/app".into(), source, ..Default::default() };
        (spec.env, spec.mounts) = (vec![env], vec![mount]);
    });
    let config = |value: &str| {
        ("configs/web/app", resource(v1::Config { data: map([("mode", value.into())]), ..Default::default() }))
    };
    agent.desire(from_ref(&api));
    until("the error", || agent.status("api").filter(|s| s.message == "config app not found")).await;
    let start = tokio::time::Instant::now();
    agent.desire_with(from_ref(&api), &[config("prod")]);
    agent.phase("api", Phase::Running).await;
    assert_eq!(seconds(start), 0);
    assert_eq!(agent.runtime.specs.lock().unwrap()["web_api"].env, ["mode=prod"]);
    let file = agent.file("run/containers/web_api/0/mode");
    agent.desire_with(&[api], &[config("dev")]);
    until("the update", || fs::read(&file).ok().filter(|v| v == b"dev")).await;
    assert_eq!(seconds(start), 0);
    assert_eq!(agent.runtime.take_calls(), ["create web_api"]);
}

#[tokio::test(start_paused = true)]
async fn unhealthy_containers_restart() {
    let mut agent = Agent::start().await;
    let exec = v1::ExecAction { command: vec!["x".into()], ..Default::default() };
    let live = v1::Probe { handler: Some(exec.into()), ..Default::default() };
    agent.desire(&[with("api", |spec| spec.liveness_probe = live.into())]);
    agent.phase("api", Phase::Running).await;
    *agent.runtime.exec.lock().unwrap() = Box::new(|_| Ok(1));
    let status = until("the restart", || agent.status("api").filter(|s| s.restarts > 0)).await;
    assert_eq!(status.exit_code, 137);
    let Some(agent_message::Msg::Event(event)) = agent.messages.recv().await.unwrap().msg else { panic!() };
    assert_eq!(
        (event.reason.as_str(), event.object.as_str(), event.message.as_str(), event.node.as_str()),
        ("Unhealthy", "container/api", "liveness probe failed", "n1")
    );
}

#[tokio::test(start_paused = true)]
async fn host_network() {
    let agent = Agent::start().await;
    agent.desire(&[with("dns", |spec| spec.host_network = true)]);
    agent.phase("dns", Phase::Running).await;
    assert!(agent.network.attached.lock().unwrap().is_empty());
    let spec = agent.runtime.specs.lock().unwrap()["web_dns"].clone();
    assert!(spec.netns.is_none() && spec.mounts.iter().all(|m| m.source == m.target && m.read_only), "{spec:?}");
    assert!(agent.network.last().namespaces.is_empty());
}

#[test]
fn spec_paths() {
    let c = container("api");
    let path = spec_path("/var/lib/atellar".as_ref(), &runtime_id(&c.meta));
    assert_eq!(path.to_str(), Some("/var/lib/atellar/containers/web_api.json"));
}
