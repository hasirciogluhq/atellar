//! The life of one container. Every container has a task of its own, so a slow
//! image pull or stop delays no other container and no networking.

use std::convert::Infallible;
use std::fs::{self, DirBuilder};
use std::future::pending;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use async_trait::async_trait;
use atellar_api::{resource, timestamp, v1};
use atellar_endpoint::{DNS4, DNS6};
use atellar_origin::Route;
use atellar_runtime::{Client, Exit, Info, Mount, Spec, State, Task};
use atellar_stream::{Feed, Items, object_key};
use tokio::sync::{mpsc, watch};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use v1::ContainerPhase as Phase;

use crate::desired::{Assignment, spec_path};
use crate::logs::log_path;
use crate::mounts::materialize;
use crate::network::Network;
use crate::probe::Prober;
use crate::restart::{Backoff, finished};

const STOP_GRACE: Duration = Duration::from_secs(10);
/// The wait after a failed setup (network, image, mounts) or removal.
const RETRY_AFTER: Duration = Duration::from_secs(5);
/// Marks the containers of the agent with `<namespace>/<name>`.
pub const KEY_LABEL: &str = "atellar.io/key";

/// The container runtime as the agent uses it; tests use a fake.
#[async_trait]
pub trait Runtime: Send + Sync {
    async fn pull(&self, image: &str) -> Result<String>;
    async fn create(&self, spec: &Spec) -> Result<Task>;
    async fn restart(&self, id: &str) -> Result<Task>;
    async fn start(&self, id: &str) -> Result<()>;
    async fn stop(&self, id: &str, grace: Duration) -> Result<Option<Exit>>;
    async fn delete(&self, id: &str) -> Result<()>;
    async fn list(&self) -> Result<Vec<Info>>;
    async fn exec(&self, id: &str, command: &[String], limit: Duration) -> Result<i32>;
}

#[async_trait]
impl Runtime for Client {
    async fn pull(&self, image: &str) -> Result<String> {
        self.pull(image).await
    }

    async fn create(&self, spec: &Spec) -> Result<Task> {
        self.create(spec).await
    }

    async fn restart(&self, id: &str) -> Result<Task> {
        self.restart(id).await
    }

    async fn start(&self, id: &str) -> Result<()> {
        self.start(id).await
    }

    async fn stop(&self, id: &str, grace: Duration) -> Result<Option<Exit>> {
        self.stop(id, grace).await
    }

    async fn delete(&self, id: &str) -> Result<()> {
        self.delete(id).await
    }

    async fn list(&self) -> Result<Vec<Info>> {
        self.list().await
    }

    async fn exec(&self, id: &str, command: &[String], limit: Duration) -> Result<i32> {
        self.exec(id, command, limit).await
    }
}

/// Where the agent keeps files, and what containers get.
pub struct Dirs {
    /// Container logs.
    pub log: PathBuf,
    /// On tmpfs: Config and Secret files, resolv.conf.
    pub run: PathBuf,
    /// The specs of the node's containers, for agent restarts.
    pub state: PathBuf,
}

/// What every container needs.
pub struct Node {
    pub name: String,
    pub dirs: Dirs,
    /// The search path of the containers.
    pub dns_domain: String,
    pub runtime: Arc<dyn Runtime>,
    pub network: Arc<dyn Network>,
    /// What the node reports to the Manager.
    pub state: Feed,
    /// Best effort messages to the Manager; dropped while it is unreachable.
    pub messages: mpsc::Sender<v1::AgentMessage>,
    /// The Configs and Secrets of the node's containers.
    pub data: watch::Sender<Items>,
    /// Signals that the runtime got an image.
    pub images: watch::Sender<()>,
}

impl Node {
    /// Reports that a container's task is stopped because of its probes.
    fn unhealthy(&self, container: &v1::Meta, why: &str) {
        let now = timestamp(SystemTime::now());
        let event = v1::Event {
            meta: v1::Meta { namespace: container.namespace.clone(), ..Default::default() }.into(),
            r#type: "Warning".into(),
            reason: "Unhealthy".into(),
            object: format!("container/{}", container.name),
            message: why.to_owned(),
            count: 1,
            node: self.name.clone(),
            first_time: now.clone().into(),
            last_time: now.into(),
            ..Default::default()
        };
        // Best effort.
        let _ = self.messages.try_send(v1::AgentMessage { msg: Some(event.into()), ..Default::default() });
    }
}

/// What the agent tells a container's task.
pub struct Handle {
    /// `None` removes the container, after which the task ends. Dropping it ends
    /// the task and leaves the container running.
    pub wanted: watch::Sender<Option<Arc<Assignment>>>,
    pub exit: watch::Sender<Option<Exit>>,
}

/// The task of one container.
pub struct Container {
    node: Arc<Node>,
    id: String,
    wanted: watch::Receiver<Option<Arc<Assignment>>>,
    exit: watch::Receiver<Option<Exit>>,
    /// What runs since before the agent started.
    existing: Option<Info>,
    /// Of the current task; 0 is none.
    cgroup: u64,
    /// `<namespace>/<name>`.
    key: String,
}

/// What the Manager is told about a container.
struct Report<'a> {
    node: &'a Node,
    current: Mutex<(Arc<Assignment>, v1::ContainerStatus)>,
}

impl<'a> Report<'a> {
    fn new(node: &'a Node, assignment: &Arc<Assignment>, existing: Option<&Info>) -> Self {
        let status = v1::ContainerStatus { phase: Phase::Creating.into(), ..Default::default() };
        let report = Self { node, current: (assignment.clone(), status).into() };
        match existing {
            // Probing it finds out at once whether it is not ready.
            Some(Info { state: State::Running(_), started_at, image_digest, .. }) => {
                report.running(started_at.unwrap_or_else(SystemTime::now), Some(image_digest.clone()), true);
            }
            _ => report.update(|_, _| {}),
        }
        report
    }

    fn update(&self, change: impl FnOnce(&mut Arc<Assignment>, &mut v1::ContainerStatus)) {
        let mut current = self.current.lock().unwrap();
        let (assignment, status) = &mut *current;
        change(assignment, status);
        let mut container = assignment.container.clone();
        let addresses = &assignment.container.status;
        container.status =
            v1::ContainerStatus { ipv4: addresses.ipv4.clone(), ipv6: addresses.ipv6.clone(), ..status.clone() }.into();
        self.node.state.put(&object_key("containers", &container.meta), resource(container.clone()));
    }

    fn phase(&self, phase: Phase, message: String) {
        self.update(|_, status| {
            status.ready = false;
            (status.phase, status.message) = (phase.into(), message);
        });
    }

    /// Without a readiness probe a running container is ready.
    fn running(&self, started: SystemTime, digest: Option<String>, ready: bool) {
        self.update(|_, status| {
            (status.phase, status.message) = (Phase::Running.into(), String::new());
            status.ready = ready;
            status.start_time = timestamp(started).into();
            if let Some(digest) = digest {
                status.image_digest = digest;
            }
        });
    }
}

impl Container {
    /// Prepares the task of a container. What runs already is reported at once,
    /// so that the first snapshot to the Manager holds it.
    pub fn new(node: Arc<Node>, id: String, wanted: Option<Arc<Assignment>>, existing: Option<Info>) -> (Self, Handle) {
        let key = match (&wanted, &existing) {
            (Some(a), _) => format!("{}/{}", a.container.meta.namespace, a.container.meta.name),
            (None, Some(info)) => info.labels.get(KEY_LABEL).cloned().unwrap_or_default(),
            (None, None) => String::new(),
        };
        let cgroup = match &existing {
            Some(Info { state: State::Running(task), .. }) => task.cgroup_id,
            _ => 0,
        };
        let (wanted_tx, wanted) = watch::channel(wanted);
        let (exit_tx, exit) = watch::channel(None);
        let container = Self { node, id, wanted, exit, existing, cgroup, key };
        if let Some(assignment) = &*container.wanted.borrow() {
            Report::new(&container.node, assignment, container.existing.as_ref());
        }
        (container, Handle { wanted: wanted_tx, exit: exit_tx })
    }

    /// Runs the container as wanted until it is not wanted any more and removed,
    /// or until the handle is dropped.
    pub async fn run(mut self) {
        loop {
            let wanted = self.wanted.borrow_and_update().clone();
            if let Some(assignment) = wanted
                && !self.supervise(assignment).await
            {
                return;
            }
            self.remove().await;
            // Wanted again, unless the agent ends.
            if self.wanted.borrow().is_none() || self.wanted.has_changed().is_err() {
                return;
            }
        }
    }

    /// Runs the container until it has to be removed; `false` when the agent
    /// ends.
    async fn supervise(&mut self, assignment: Arc<Assignment>) -> bool {
        let existing = self.existing.take();
        let report = Report::new(&self.node, &assignment, existing.as_ref());
        // Runtime calls are not interrupted: the next call for the container must
        // not overlap with them.
        let stop = CancellationToken::new();
        let node = self.node.clone();
        let mut wanted = self.wanted.clone();
        let save = |assignment: &Assignment| {
            if let Err(e) = assignment.save(&node.dirs.state) {
                tracing::warn!(container = self.id, "save container spec: {e:#}");
            }
        };
        save(&assignment);
        let follow = async {
            let removed = loop {
                if wanted.changed().await.is_err() {
                    break false;
                }
                match &*wanted.borrow_and_update() {
                    // Labels changed.
                    Some(new) if assignment.same(new) => {
                        save(new);
                        report.update(|current, _| *current = new.clone());
                    }
                    _ => break true,
                }
            };
            stop.cancel();
            removed
        };
        let dir = directory(&self.node, &self.id);
        let supervisor = Supervisor {
            node: &self.node,
            id: &self.id,
            dir: &dir,
            assignment: &assignment,
            report: &report,
            stop: &stop,
            exit: &mut self.exit,
            cgroup: &mut self.cgroup,
            route: Route::Host,
            started: SystemTime::UNIX_EPOCH,
        };
        let files = stop.run_until_cancelled(update_files(&self.node, &dir, &assignment.container));
        let (removed, _, _) = tokio::join!(follow, files, supervisor.run(existing));
        removed
    }

    /// Removes the container, its network and files, however often it takes.
    async fn remove(&mut self) {
        while let Err(e) = self.try_remove().await {
            tracing::warn!(container = self.id, "remove container: {e:#}");
            sleep(RETRY_AFTER).await;
        }
        self.node.state.delete(&atellar_stream::key("containers", &self.key));
        tracing::info!(container = self.id, "container removed");
    }

    async fn try_remove(&mut self) -> Result<()> {
        let (node, id) = (&self.node, &self.id);
        // Without its spec the next agent would finish the removal.
        missing_ok(fs::remove_file(spec_path(&node.dirs.state, id)))?;
        node.runtime.stop(id, STOP_GRACE).await?;
        node.runtime.delete(id).await?;
        node.network.cgroup(self.cgroup, 0, None).await?;
        self.cgroup = 0;
        node.network.detach(id).await?;
        missing_ok(fs::remove_dir_all(directory(node, id)))
    }
}

fn missing_ok(result: std::io::Result<()>) -> Result<()> {
    match result {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Holds the container's Config and Secret files and its resolv.conf.
fn directory(node: &Node, id: &str) -> PathBuf {
    node.dirs.run.join("containers").join(id)
}

/// Resolves the env and mounts of a container and writes its files, which only
/// root may look for.
fn write_files(dir: &Path, container: &v1::Container, data: &Items) -> Result<(Vec<String>, Vec<Mount>)> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    materialize(dir, container, data)
}

/// Brings changed Configs and Secrets to the files of a container.
async fn update_files(node: &Node, dir: &Path, container: &v1::Container) {
    let mut data = node.data.subscribe();
    while data.changed().await.is_ok() {
        if let Err(e) = write_files(dir, container, &data.borrow_and_update()) {
            tracing::warn!(dir = %dir.display(), "update container files: {e:#}");
        }
    }
}

/// Runs a container for one version of its spec: creates it, restarts it per
/// policy with backoff, runs its probes and reports its status.
struct Supervisor<'a> {
    node: &'a Node,
    id: &'a str,
    dir: &'a Path,
    assignment: &'a Assignment,
    report: &'a Report<'a>,
    /// Ends every wait.
    stop: &'a CancellationToken,
    exit: &'a mut watch::Receiver<Option<Exit>>,
    cgroup: &'a mut u64,
    route: Route,
    /// Of the current task; older exits are of earlier ones.
    started: SystemTime,
}

impl Supervisor<'_> {
    /// Returns `None` once stopped.
    async fn run(mut self, existing: Option<Info>) -> Option<Infallible> {
        let policy = self.assignment.container.spec.restart_policy.as_known().unwrap_or_default();
        let mut backoff = Backoff::default();
        let mut exit = None;
        match existing {
            Some(Info { state: State::Running(_), started_at, .. }) => {
                self.started = started_at.unwrap_or_else(SystemTime::now);
                self.adopt().await?;
            }
            // A job that ended while no agent ran must not run again.
            Some(Info { state: State::Exited { code, at }, started_at, image_digest, .. })
                if finished(policy, code).is_some() =>
            {
                self.report.running(started_at.unwrap_or(at), Some(image_digest), false);
                exit = Some((code, at));
            }
            // Any other is created again: its files may be gone (reboot).
            _ => self.prepare().await?,
        }
        loop {
            let (code, at) = match exit.take() {
                Some(exit) => exit,
                None => self.wait().await?,
            };
            self.report.update(|_, status| {
                (status.exit_code, status.finish_time) = (code, timestamp(at).into());
            });
            if let Some(phase) = finished(policy, code) {
                self.report.phase(phase, format!("exited with code {code}"));
                self.stop.cancelled().await;
                return None;
            }
            let mut delay = backoff.after(at.duration_since(self.started).unwrap_or_default());
            let when = if delay.is_zero() { String::new() } else { format!(" in {delay:?}") };
            self.report.phase(Phase::Backoff, format!("exited with code {code}, restarting{when}"));
            self.stop.run_until_cancelled(sleep(delay)).await?;
            self.report.update(|_, status| status.restarts += 1);
            while let Err(e) = self.restart().await {
                delay = backoff.after(Duration::ZERO);
                self.report.phase(Phase::Backoff, format!("{e:#}"));
                self.stop.run_until_cancelled(sleep(delay)).await?;
            }
        }
    }

    /// Takes over a container that runs since before the agent started. It
    /// keeps running while that fails.
    async fn adopt(&mut self) -> Option<()> {
        while let Err(e) = async {
            self.attach(true).await?;
            self.node.network.cgroup(0, *self.cgroup, self.assignment.domain()).await
        }
        .await
        {
            tracing::warn!(container = self.id, "adopt container: {e:#}");
            self.stop.run_until_cancelled(sleep(RETRY_AFTER)).await?;
        }
        Some(())
    }

    /// Creates and starts the container, retrying until it works.
    async fn prepare(&mut self) -> Option<()> {
        let (mut data, mut images) = (self.node.data.subscribe(), self.node.images.subscribe());
        while let Err(e) = self.create().await {
            if self.stop.is_cancelled() {
                return None;
            }
            self.report.phase(Phase::Creating, format!("{e:#}"));
            // It may have failed because of a missing Config, Secret or image.
            let retry = async {
                tokio::select! {
                    () = sleep(RETRY_AFTER) => {}
                    Ok(()) = data.changed() => {}
                    Ok(()) = images.changed() => {}
                }
            };
            self.stop.run_until_cancelled(retry).await?;
        }
        Some(())
    }

    /// Creates the container's network, or restores it.
    async fn attach(&mut self, running: bool) -> Result<Option<PathBuf>> {
        if self.assignment.domain().is_none() {
            return Ok(None);
        }
        let attached = self.node.network.attach(self.assignment, running).await.context("network")?;
        self.route = attached.route;
        Ok(Some(attached.netns))
    }

    async fn create(&mut self) -> Result<()> {
        let netns = self.attach(false).await?;
        self.node.runtime.delete(self.id).await?;
        let (meta, spec) = (&self.assignment.container.meta, &self.assignment.container.spec);
        let (env, files) = write_files(self.dir, &self.assignment.container, &self.node.data.borrow())?;
        let mut mounts = self.dns_mounts()?;
        mounts.extend(files);
        self.report.phase(Phase::Creating, format!("pulling {}", spec.image));
        let pull = self.stop.run_until_cancelled(self.node.runtime.pull(&spec.image)).await;
        let digest = pull.context("stopped")?.with_context(|| format!("pull {}", spec.image))?;
        self.report.update(|_, status| status.image_digest = digest);
        let task = self
            .node
            .runtime
            .create(&Spec {
                id: self.id.to_owned(),
                image: spec.image.clone(),
                command: spec.command.clone(),
                args: spec.args.clone(),
                working_dir: spec.working_dir.clone(),
                env,
                mounts,
                netns,
                runtime: self.assignment.namespace.runtime_class.as_known().unwrap_or_default(),
                privileged: spec.privileged,
                cpu_request_millis: spec.resources.cpu_request_millis,
                cpu_limit_millis: spec.resources.cpu_limit_millis,
                memory_limit_bytes: spec.resources.memory_limit_bytes,
                pids_limit: spec.resources.pids_limit,
                labels: [(KEY_LABEL.to_owned(), format!("{}/{}", meta.namespace, meta.name))].into(),
                log_path: log_path(&self.node.dirs.log, &meta.namespace, &meta.name),
                hostname: meta.name.clone(),
            })
            .await?;
        self.start(task).await
    }

    async fn restart(&mut self) -> Result<()> {
        self.attach(false).await?;
        let task = self.node.runtime.restart(self.id).await?;
        self.start(task).await
    }

    /// Maps the created task's cgroup, then starts it: connections the
    /// application opens at once must already see socket load balancing.
    async fn start(&mut self, task: Task) -> Result<()> {
        self.node.network.cgroup(*self.cgroup, task.cgroup_id, self.assignment.domain()).await?;
        *self.cgroup = task.cgroup_id;
        self.started = SystemTime::now();
        self.node.runtime.start(self.id).await?;
        let ready = !self.assignment.container.spec.readiness_probe.is_set();
        self.report.running(self.started, None, ready);
        Ok(())
    }

    /// Runs the probes until the task exits and returns its exit code and time.
    /// A failed startup or liveness probe stops the task, which then counts as
    /// an exit like any other.
    async fn wait(&mut self) -> Option<(i32, SystemTime)> {
        let (id, started) = (self.id, self.started);
        let (node, container) = (self.node, &self.assignment.container);
        let own = container.status.ipv4.parse().ok().filter(|_| self.route != Route::Host);
        let addr = own.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let prober = Prober { runtime: node.runtime.clone(), id: id.to_owned(), addr, route: self.route.clone() };
        let ready = |ready| self.report.update(|_, status| status.ready = ready);
        let probes = async {
            let why = prober.watch(&container.spec, started, ready).await;
            node.unhealthy(&container.meta, why);
            loop {
                match node.runtime.stop(id, STOP_GRACE).await {
                    Ok(Some(exit)) => return (exit.code, exit.at),
                    // It has lost its task, which the watcher reports.
                    Ok(None) => return pending().await,
                    Err(e) => tracing::warn!(container = id, "stop unhealthy container: {e:#}"),
                }
                sleep(RETRY_AFTER).await;
            }
        };
        let exited = async {
            let exit = self.exit.wait_for(|exit| exit.as_ref().is_some_and(|e| e.at >= started)).await;
            match exit.ok().and_then(|exit| exit.as_ref().map(|e| (e.code, e.at))) {
                Some(exit) => exit,
                // The agent ends.
                None => pending().await,
            }
        };
        let either = async {
            tokio::select! {
                exit = exited => exit,
                exit = probes => exit,
            }
        };
        self.stop.run_until_cancelled(either).await
    }

    /// Gives the container its resolver: the node's in the host network (the DNS
    /// server itself forwards to them), the Atellar DNS server otherwise.
    fn dns_mounts(&self) -> Result<Vec<Mount>> {
        let mount = |source: PathBuf, target: &str| Mount { source, target: target.into(), read_only: true };
        if self.assignment.domain().is_none() {
            let files = ["/etc/resolv.conf", "/etc/hosts", "/run/systemd/resolve"];
            return Ok(files.into_iter().filter(|f| Path::new(f).exists()).map(|f| mount(f.into(), f)).collect());
        }
        let (domain, container) = (&self.node.dns_domain, &self.assignment.container);
        let resolv = format!("nameserver {DNS4}\nnameserver {DNS6}\nsearch {domain}\noptions ndots:2\n");
        let hosts = format!("127.0.0.1 localhost\n::1 localhost\n{} {}\n", container.status.ipv4, container.meta.name);
        [("resolv.conf", resolv), ("hosts", hosts)]
            .into_iter()
            .map(|(name, content)| {
                fs::write(self.dir.join(name), content)?;
                Ok(mount(self.dir.join(name), &format!("/etc/{name}")))
            })
            .collect()
    }
}
