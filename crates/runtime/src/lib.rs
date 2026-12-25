//! Runs the node's containers through containerd.
//!
//! Logs: each task's stdout and stderr are fifos read by the [`Client`], which
//! writes them as JSON lines to the container's log file. The shim holds the fifos
//! open, so tasks keep running when the agent stops; their output waits in the pipe
//! and [`Client::open`] attaches to every task again. Output still in the pipe when
//! a task exits while no agent runs is lost.
#![cfg(target_os = "linux")]

mod image;
mod log;
mod spec;
#[cfg(test)]
mod tests;
mod user;

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    pin::pin,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail};
use containerd_client::{
    connect,
    events::TaskExit,
    services::v1::{
        Container, CreateContainerRequest, CreateRequest, CreateTaskRequest, DeleteContainerRequest,
        DeleteImageRequest, DeleteProcessRequest, DeleteRequest, DeleteTaskRequest, ExecProcessRequest,
        GetContainerRequest, GetRequest, KillRequest, ListContainersRequest, ListImagesRequest, ListTasksRequest,
        PublishRequest, StartRequest, SubscribeRequest, UpdateContainerRequest, WaitRequest,
        container::Runtime,
        containers_client::ContainersClient,
        events_client::EventsClient,
        images_client::ImagesClient,
        leases_client::LeasesClient,
        snapshots::{MountsRequest, PrepareSnapshotRequest, RemoveSnapshotRequest, snapshots_client::SnapshotsClient},
        tasks_client::TasksClient,
    },
    types::{
        self,
        v1::{Process, Status as TaskStatus},
    },
};
use nix::sys::signal::Signal;
use prost::Message;
use prost_types::{Any, FieldMask, Timestamp};
use serde_json::{Value, json};
use tokio::time::{Instant, MissedTickBehavior, interval, sleep, sleep_until, timeout};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tonic::{Code, Request, Status, transport::Channel};

pub use crate::spec::{Mount, Spec};
use crate::{
    image::Image,
    log::{LogFile, Output},
};

const NAMESPACE: &str = "atellar";
const SNAPSHOTTER: &str = "overlayfs";
const FIFO_ROOT: &str = "/run/atellar/fifo";

// Labels of this crate; `list` strips them.
const LOG_LABEL: &str = "atellar.runtime/log";
const DIGEST_LABEL: &str = "atellar.runtime/digest";
const STARTED_LABEL: &str = "atellar.runtime/started";

/// containerd's exit code for a process whose end nobody saw.
const UNKNOWN_EXIT_CODE: i32 = 255;

const EXIT_TOPIC: &str = "/tasks/exit";
const IMAGE_TOPICS: [&str; 2] = ["/images/create", "/images/update"];
/// Published by [`Client::watch`] to itself.
const SUBSCRIBED_TOPIC: &str = "/atellar/subscribed";

/// A created task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Task {
    pub pid: u32,
    /// The inode of its cgroup v2 directory, which is the id eBPF programs see.
    pub cgroup_id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Its task was deleted by `stop`, or lost in a crash of containerd.
    NoTask,
    /// Its task was not started yet.
    Created,
    Running(Task),
    /// Kept until `restart`, `stop` or `delete`.
    Exited {
        code: i32,
        at: SystemTime,
    },
}

#[derive(Clone, Debug)]
pub struct Info {
    pub id: String,
    pub labels: HashMap<String, String>,
    pub image_digest: String,
    pub started_at: Option<SystemTime>,
    pub state: State,
}

/// The exit of a container's main process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exit {
    pub id: String,
    pub code: i32,
    pub at: SystemTime,
}

/// What [`Client::watch`] reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Exit(Exit),
    /// An image arrived or changed.
    Image,
}

/// Manages the containers of the "atellar" containerd namespace. Calls for the same
/// container ID must not overlap.
pub struct Client {
    channel: Channel,
    logs: Mutex<HashMap<String, Logs>>,
    execs: TaskTracker,
}

/// The log file is opened once per container and shared by all its tasks.
struct Logs {
    file: Arc<Mutex<LogFile>>,
    task: Option<Output>,
}

impl Client {
    /// Connects to containerd and attaches to the output of every existing task.
    pub async fn open(socket: impl AsRef<Path>) -> Result<Client> {
        let socket = socket.as_ref();
        let channel = connect(socket).await.with_context(|| format!("connect to {}", socket.display()))?;
        let client = Client { channel, logs: Mutex::default(), execs: TaskTracker::new() };
        for (container, process) in client.containers().await? {
            // A task in an unknown state has no fifo paths.
            if let Some(process) = process.filter(|p| p.status() != TaskStatus::Unknown) {
                client.attach(&container, process.stdout.as_ref(), process.stderr.as_ref())?;
            }
        }
        Ok(client)
    }

    /// Stops reading output; containers keep running.
    pub async fn close(self) {
        self.execs.close();
        self.execs.wait().await;
        let logs = self.logs.into_inner().unwrap();
        for output in logs.into_values().filter_map(|l| l.task) {
            output.detach().await;
        }
    }

    /// Fetches and unpacks an image unless it is present and returns its digest.
    pub async fn pull(&self, image: &str) -> Result<String> {
        let name = image::full_name(image)?;
        if let Some(image) = image::load(&self.channel, &name).await? {
            return Ok(image.digest);
        }
        image::pull(&self.channel, &name).await?;
        Ok(image::load(&self.channel, &name).await?.context("the pulled image is incomplete")?.digest)
    }

    /// Creates the container and its task without starting it, so the caller can set
    /// up the task's cgroup before `start`. The image must have been pulled.
    pub async fn create(&self, spec: &Spec) -> Result<Task> {
        let name = image::full_name(&spec.image)?;
        let image = image::load(&self.channel, &name).await?.with_context(|| format!("image {name} is missing"))?;
        // Keeps containerd from collecting the snapshot before the container uses it.
        let mut leases = LeasesClient::new(self.channel.clone());
        let expire = Timestamp::from(SystemTime::now() + Duration::from_secs(24 * 3600)).to_string();
        let labels = HashMap::from([("containerd.io/gc.expire".to_owned(), expire)]);
        let lease = leases.create(request(CreateRequest { labels, ..Default::default() })).await?.into_inner();
        let lease = lease.lease.context("no lease")?.id;
        let task = self.create_leased(spec, &image, &lease).await;
        if let Err(e) = leases.delete(request(DeleteRequest { id: lease, sync: false })).await {
            tracing::warn!(container = spec.id, "delete the lease: {e}");
        }
        task
    }

    async fn create_leased(&self, spec: &Spec, image: &Image, lease: &str) -> Result<Task> {
        let snapshot = PrepareSnapshotRequest {
            snapshotter: SNAPSHOTTER.into(),
            key: spec.id.clone(),
            parent: image.snapshot.clone(),
            ..Default::default()
        };
        let mut snapshot = request(snapshot);
        snapshot.metadata_mut().insert("containerd-lease", lease.parse()?);
        // An existing container fails here, before anything that `delete` would undo.
        let rootfs = SnapshotsClient::new(self.channel.clone()).prepare(snapshot).await?.into_inner().mounts;
        let task = async {
            let user = user::resolve(image.config.user().as_deref().unwrap_or_default(), rootfs.clone()).await?;
            let mut labels = spec.labels.clone();
            labels.insert(LOG_LABEL.into(), spec.log_path.display().to_string());
            labels.insert(DIGEST_LABEL.into(), image.digest.clone());
            let container = Container {
                id: spec.id.clone(),
                labels,
                image: image.name.clone(),
                runtime: Some(Runtime { name: spec::runtime_name(spec.runtime).into(), options: None }),
                spec: Some(oci_any("Spec", &spec::oci_spec(spec, &image.config, &user)?)),
                snapshotter: SNAPSHOTTER.into(),
                snapshot_key: spec.id.clone(),
                ..Default::default()
            };
            let create = request(CreateContainerRequest { container: Some(container.clone()) });
            ContainersClient::new(self.channel.clone()).create(create).await?;
            self.create_task(&container, rootfs).await
        };
        let task = task.await;
        if task.is_err()
            && let Err(e) = self.delete(&spec.id).await
        {
            tracing::warn!(container = spec.id, "remove the failed container: {e:#}");
        }
        task
    }

    /// Replaces the container's exited task with a new created one; `start` runs it.
    /// The log file keeps growing.
    pub async fn restart(&self, id: &str) -> Result<Task> {
        self.delete_task(id).await?;
        let container = container(&self.channel, id).await?;
        let mounts = MountsRequest { snapshotter: SNAPSHOTTER.into(), key: id.to_owned() };
        let rootfs = SnapshotsClient::new(self.channel.clone()).mounts(request(mounts)).await?.into_inner().mounts;
        self.create_task(&container, rootfs).await
    }

    async fn create_task(&self, container: &Container, rootfs: Vec<types::Mount>) -> Result<Task> {
        let fifos = fifo_dir(&container.id);
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&fifos)?;
        let (stdout, stderr) = (fifos.join("stdout"), fifos.join("stderr"));
        self.attach(container, &stdout, &stderr)?;
        let task = CreateTaskRequest {
            container_id: container.id.clone(),
            rootfs,
            stdout: stdout.display().to_string(),
            stderr: stderr.display().to_string(),
            ..Default::default()
        };
        let pid = self.tasks().create(request(task)).await?.into_inner().pid;
        Ok(Task { pid, cgroup_id: cgroup_id(pid)? })
    }

    /// Starts a task made by `create` or `restart`.
    pub async fn start(&self, id: &str) -> Result<()> {
        let now = Timestamp::from(SystemTime::now()).to_string();
        let labels = HashMap::from([(STARTED_LABEL.to_owned(), now)]);
        let update = UpdateContainerRequest {
            container: Some(Container { id: id.to_owned(), labels, ..Default::default() }),
            update_mask: Some(FieldMask { paths: vec![format!("labels.{STARTED_LABEL}")] }),
        };
        ContainersClient::new(self.channel.clone()).update(request(update)).await?;
        self.tasks().start(request(StartRequest { container_id: id.to_owned(), ..Default::default() })).await?;
        Ok(())
    }

    /// Sends SIGTERM, then SIGKILL after `grace`, and deletes the task. The container
    /// stays for `restart`. Returns the exit, `None` for a container without a task:
    /// the shim may end before it has published the event of it.
    pub async fn stop(&self, id: &str, grace: Duration) -> Result<Option<Exit>> {
        let mut exit = None;
        if self.process(id).await?.is_some() {
            let mut tasks = self.tasks();
            let wait = request(WaitRequest { container_id: id.to_owned(), ..Default::default() });
            let mut exited = pin!(tasks.wait(wait));
            kill(&self.channel, id, "", Signal::SIGTERM).await?;
            let exited = match timeout(grace, &mut exited).await {
                Ok(exited) => exited,
                Err(_) => {
                    kill(&self.channel, id, "", Signal::SIGKILL).await?;
                    exited.await
                }
            };
            if let Some(exited) = found(exited)?.map(|r| r.into_inner()) {
                exit = Some(Exit { id: id.into(), code: exited.exit_status as i32, at: time(exited.exited_at)? });
            }
        }
        self.delete_task(id).await?;
        Ok(exit)
    }

    /// Kills the task and removes the container, its snapshot, fifos and open log. A
    /// missing container is fine.
    pub async fn delete(&self, id: &str) -> Result<()> {
        self.stop(id, Duration::ZERO).await?;
        let snapshot = RemoveSnapshotRequest { snapshotter: SNAPSHOTTER.into(), key: id.to_owned() };
        found(SnapshotsClient::new(self.channel.clone()).remove(request(snapshot)).await)?;
        let container = DeleteContainerRequest { id: id.to_owned() };
        found(ContainersClient::new(self.channel.clone()).delete(request(container)).await)?;
        self.logs.lock().unwrap().remove(id);
        match fs::remove_dir_all(fifo_dir(id)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e).context("remove the fifos"),
            _ => Ok(()),
        }
    }

    /// Removes the images that no container uses and that did not arrive or
    /// change since `since`; returns how many.
    pub async fn remove_unused_images(&self, since: SystemTime) -> Result<usize> {
        let mut images = ImagesClient::new(self.channel.clone());
        let mut unused = images.list(request(ListImagesRequest::default())).await?.into_inner().images;
        // Listed after the images: a container that comes now uses a listed one.
        let used: HashSet<String> =
            self.containers().await?.into_iter().map(|(container, _)| container.image).collect();
        unused.retain(|image| {
            let changed = image.updated_at.and_then(|at| SystemTime::try_from(at).ok());
            !used.contains(&image.name) && changed.is_none_or(|at| at < since)
        });
        for image in &unused {
            let delete = DeleteImageRequest { name: image.name.clone(), sync: true, ..Default::default() };
            found(images.delete(request(delete)).await)?;
        }
        Ok(unused.len())
    }

    /// Every container of the namespace.
    pub async fn list(&self) -> Result<Vec<Info>> {
        let mut infos = Vec::new();
        for (mut container, process) in self.containers().await? {
            let mut state = task_state(process.as_ref());
            for _ in 0..100 {
                if state.is_ok() {
                    break;
                }
                // It has exited, which containerd may report a moment later.
                sleep(Duration::from_millis(10)).await;
                state = task_state(self.process(&container.id).await?.as_ref());
            }
            container.labels.remove(LOG_LABEL);
            let started = container.labels.remove(STARTED_LABEL);
            infos.push(Info {
                image_digest: container.labels.remove(DIGEST_LABEL).unwrap_or_default(),
                started_at: started.and_then(|s| s.parse::<Timestamp>().ok()?.try_into().ok()),
                state: state.with_context(|| format!("container {}", container.id))?,
                id: container.id,
                labels: container.labels,
            });
        }
        Ok(infos)
    }

    /// Reports new images and the exits of containers' main processes as they happen.
    /// After every (re)connect it also reports every started container whose task has
    /// exited or is gone, since its exit may have been missed; the caller ignores exits
    /// from before its task started.
    pub async fn watch(&self, mut on_event: impl FnMut(Event)) -> ! {
        loop {
            if let Err(e) = self.forward_events(&mut on_event).await {
                tracing::warn!("containerd events: {e:#}");
            }
            sleep(Duration::from_secs(1)).await;
        }
    }

    async fn forward_events(&self, on_event: &mut impl FnMut(Event)) -> Result<()> {
        let [created, updated] = IMAGE_TOPICS;
        let filters = [EXIT_TOPIC, SUBSCRIBED_TOPIC, created, updated]
            .map(|t| format!(r#"topic=="{t}",namespace=="{NAMESPACE}""#));
        let mut client = EventsClient::new(self.channel.clone());
        let mut publisher = client.clone();
        let mut subscribing = pin!(client.subscribe(request(SubscribeRequest { filters: filters.to_vec() })));
        // containerd first answers with the first event. Publishing one until it comes
        // back proves the subscription, so no exit falls between it and the list.
        let mut retry = interval(Duration::from_millis(100));
        retry.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut events = loop {
            tokio::select! {
                events = &mut subscribing => break events?.into_inner(),
                _ = retry.tick() => {
                    let event = Some(Any::default());
                    publisher.publish(request(PublishRequest { topic: SUBSCRIBED_TOPIC.into(), event })).await?;
                }
            }
        };
        // Before the list: a task started after it has not exited.
        let listed = SystemTime::now();
        for info in self.list().await? {
            match info.state {
                State::Exited { code, at } => on_event(Event::Exit(Exit { id: info.id, code, at })),
                State::NoTask if info.started_at.is_some() => {
                    on_event(Event::Exit(Exit { id: info.id, code: UNKNOWN_EXIT_CODE, at: listed }));
                }
                _ => {}
            }
        }
        while let Some(event) = events.message().await? {
            if IMAGE_TOPICS.contains(&&*event.topic) {
                on_event(Event::Image);
            }
            if event.topic != EXIT_TOPIC {
                continue;
            }
            let exit = TaskExit::decode(event.event.unwrap_or_default().value.as_slice())?;
            if exit.id == exit.container_id {
                // Any other is an exec process.
                on_event(Event::Exit(Exit { id: exit.id, code: exit.exit_status as i32, at: time(exit.exited_at)? }));
            }
        }
        bail!("the event stream ended")
    }

    /// Runs a command in the container and returns its exit code; output is discarded.
    /// The process is killed after `limit` or when the caller drops the future.
    pub async fn exec(&self, id: &str, command: &[String], limit: Duration) -> Result<i32> {
        let abandoned = CancellationToken::new();
        let _guard = abandoned.clone().drop_guard();
        let deadline = Instant::now() + limit;
        // A task of its own, so that it can clean up after the caller is gone.
        let run = exec(self.channel.clone(), id.to_owned(), command.to_vec(), deadline, abandoned);
        self.execs.spawn(run).await?
    }

    fn tasks(&self) -> TasksClient<Channel> {
        TasksClient::new(self.channel.clone())
    }

    /// The container's task.
    async fn process(&self, id: &str) -> Result<Option<Process>> {
        let get = request(GetRequest { container_id: id.to_owned(), ..Default::default() });
        Ok(found(self.tasks().get(get).await)?.and_then(|r| r.into_inner().process))
    }

    /// Every container with its task.
    async fn containers(&self) -> Result<Vec<(Container, Option<Process>)>> {
        // Streamed, since a list of large specs exceeds the size of a message.
        let list = request(ListContainersRequest::default());
        let mut stream = ContainersClient::new(self.channel.clone()).list_stream(list).await?.into_inner();
        let mut containers = Vec::new();
        while let Some(message) = stream.message().await? {
            containers.extend(message.container);
        }
        let mut tasks = self.tasks().max_decoding_message_size(usize::MAX);
        let tasks = tasks.list(request(ListTasksRequest::default())).await?.into_inner().tasks;
        let mut tasks: HashMap<String, Process> = tasks.into_iter().map(|p| (p.id.clone(), p)).collect();
        let mut listed = Vec::with_capacity(containers.len());
        for container in containers {
            let process = match tasks.remove(&container.id) {
                // The list leaves out a task whose shim does not answer; only this
                // tells it from none.
                None => self.process(&container.id).await?,
                process => process,
            };
            listed.push((container, process));
        }
        Ok(listed)
    }

    /// Starts copying a task's fifos into the container's log file.
    fn attach(&self, container: &Container, stdout: &Path, stderr: &Path) -> Result<()> {
        let mut logs = self.logs.lock().unwrap();
        let file = match logs.get(&container.id) {
            Some(logs) => logs.file.clone(),
            None => {
                let path = container.labels.get(LOG_LABEL).context("the container has no log path")?;
                Arc::new(Mutex::new(LogFile::open(path.as_ref())))
            }
        };
        let task = Some(Output::attach(stdout, stderr, &file)?);
        logs.insert(container.id.clone(), Logs { file, task });
        Ok(())
    }

    /// Deletes the container's exited task, if it has one, after its last output.
    async fn delete_task(&self, id: &str) -> Result<()> {
        let process = self.process(id).await?;
        if let Some(process) = &process
            && !matches!(process.status(), TaskStatus::Stopped | TaskStatus::Unknown)
        {
            bail!("the task of {id} is {}", process.status().as_str_name());
        }
        let output = self.logs.lock().unwrap().get_mut(id).and_then(|l| l.task.take());
        if let Some(output) = output {
            output.drain().await;
        }
        if process.is_some() {
            found(self.tasks().delete(request(DeleteTaskRequest { container_id: id.to_owned() })).await)?;
        }
        Ok(())
    }
}

async fn exec(
    channel: Channel,
    id: String,
    command: Vec<String>,
    deadline: Instant,
    abandoned: CancellationToken,
) -> Result<i32> {
    let spec = container(&channel, &id).await?.spec.context("the container has no spec")?;
    let mut process = serde_json::from_slice::<Value>(&spec.value)?["process"].take();
    process["args"] = json!(command);
    let exec_id = format!("exec-{:x}", SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_nanos());
    let mut tasks = TasksClient::new(channel.clone());
    let create = ExecProcessRequest {
        container_id: id.clone(),
        exec_id: exec_id.clone(),
        spec: Some(oci_any("Process", &process)),
        ..Default::default()
    };
    tasks.exec(request(create)).await?;

    let mut waiter = tasks.clone();
    let run = async {
        tasks.start(request(StartRequest { container_id: id.clone(), exec_id: exec_id.clone() })).await?;
        let mut exited = pin!(waiter.wait(request(WaitRequest { container_id: id.clone(), exec_id: exec_id.clone() })));
        let reason = tokio::select! {
            exited = &mut exited => return Ok(exited?.into_inner().exit_status as i32),
            () = sleep_until(deadline) => "timed out",
            () = abandoned.cancelled() => "canceled",
        };
        kill(&channel, &id, &exec_id, Signal::SIGKILL).await?;
        exited.await?;
        bail!("{} {reason}", command.join(" "))
    };
    let code = run.await;
    let delete = request(DeleteProcessRequest { container_id: id.clone(), exec_id });
    if let Err(e) = found(tasks.delete_process(delete).await) {
        tracing::warn!(container = id, "delete an exec process: {e}");
    }
    code
}

/// Signals a container's main process (empty `exec_id`) or an exec process; an
/// exited one is fine.
async fn kill(channel: &Channel, id: &str, exec_id: &str, signal: Signal) -> Result<()> {
    let kill = KillRequest {
        container_id: id.to_owned(),
        exec_id: exec_id.to_owned(),
        signal: signal as u32,
        ..Default::default()
    };
    found(TasksClient::new(channel.clone()).kill(request(kill)).await)?;
    Ok(())
}

async fn container(channel: &Channel, id: &str) -> Result<Container> {
    let get = request(GetContainerRequest { id: id.to_owned() });
    let container = ContainersClient::new(channel.clone()).get(get).await?.into_inner().container;
    container.with_context(|| format!("container {id} is missing"))
}

fn request<T>(message: T) -> Request<T> {
    let mut request = Request::new(message);
    request.metadata_mut().insert("containerd-namespace", NAMESPACE.parse().unwrap());
    request
}

/// Turns "not found" into `None`.
fn found<T>(result: Result<T, Status>) -> Result<Option<T>, Status> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.code() == Code::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// An OCI runtime spec type as containerd stores it.
fn oci_any(kind: &str, value: &Value) -> Any {
    let type_url = format!("types.containerd.io/opencontainers/runtime-spec/1/{kind}");
    Any { type_url, value: value.to_string().into_bytes() }
}

fn time(at: Option<Timestamp>) -> Result<SystemTime> {
    Ok(at.unwrap_or_default().try_into()?)
}

fn task_state(process: Option<&Process>) -> Result<State> {
    Ok(match process {
        Some(p) if p.status() == TaskStatus::Running => {
            State::Running(Task { pid: p.pid, cgroup_id: cgroup_id(p.pid)? })
        }
        Some(p) if p.status() == TaskStatus::Stopped => {
            State::Exited { code: p.exit_status as i32, at: time(p.exited_at)? }
        }
        Some(_) => State::Created,
        None => State::NoTask,
    })
}

fn cgroup_id(pid: u32) -> Result<u64> {
    let cgroups = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    let path = cgroups.lines().find_map(|l| l.strip_prefix("0::/")).context("no cgroup v2")?;
    Ok(fs::metadata(Path::new("/sys/fs/cgroup").join(path))?.ino())
}

fn fifo_dir(id: &str) -> PathBuf {
    Path::new(FIFO_ROOT).join(id)
}
