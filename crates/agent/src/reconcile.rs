//! Makes the node match the last complete state from the Manager: a task for
//! every container, wanted or being removed, and the network.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use atellar_runtime::{Exit, State};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{Instant, MissedTickBehavior, interval, sleep_until, timeout};
use tokio_util::sync::CancellationToken;

use crate::container::{Container, Handle, KEY_LABEL, Node};
use crate::desired::{self, Assignment, Desired};
use crate::manager::Manager;
use crate::watch::Repairs;

/// Paces peer health reports and tries again what failed.
/// Everything else is acted on as it happens.
const TICK: Duration = Duration::from_secs(5);
/// How often the whole network is set again, for changes the kernel did not
/// tell of.
const RESYNC_EVERY: Duration = Duration::from_secs(30);
/// How long the agent's end waits for runtime calls in progress.
const END_TIMEOUT: Duration = Duration::from_secs(5);

/// The containers with a task, by runtime ID.
#[derive(Clone, Default)]
pub struct Containers(Arc<Mutex<HashMap<String, Running>>>);

struct Running {
    handle: Handle,
    task: AbortHandle,
    /// What it was last wanted as.
    last: Option<Arc<Assignment>>,
}

impl Containers {
    /// Hands an exit to its container; the latest one counts.
    pub fn exit(&self, exit: Exit) {
        if let Some(running) = self.0.lock().unwrap().get(&exit.id) {
            running.handle.exit.send_if_modified(|last| {
                let newer = last.as_ref().is_none_or(|last| last.at < exit.at);
                if newer {
                    *last = Some(exit);
                }
                newer
            });
        }
    }
}

pub struct Reconciler {
    pub node: Arc<Node>,
    manager: Arc<Manager>,
    pub containers: Containers,
    tasks: JoinSet<()>,
    /// The containers of the last agent, which go on until the first sync.
    restored: HashMap<String, Arc<Assignment>>,
    desired: Option<Desired>,
    /// What runs on the node without a saved spec; the first sync decides.
    unknown: Vec<atellar_runtime::Info>,
    /// The network last applied without an error, and when.
    applied: Option<(desired::Network, Instant)>,
    repairs: Repairs,
}

impl Reconciler {
    pub fn new(node: Arc<Node>, manager: Arc<Manager>) -> Self {
        Self {
            node,
            manager,
            containers: Containers::default(),
            tasks: JoinSet::new(),
            restored: HashMap::new(),
            desired: None,
            unknown: Vec::new(),
            applied: None,
            repairs: Repairs::default(),
        }
    }

    /// Takes over what runs on the node before the Manager is reachable:
    /// containers with a saved spec go on under a task, the others are removed
    /// once the Manager's state arrives.
    pub async fn restore(&mut self) -> Result<()> {
        let mut found = self.node.runtime.list().await?;
        found.retain(|info| info.labels.contains_key(KEY_LABEL));
        self.manager.restore_lease(&self.node.dirs, found.iter().any(|i| matches!(i.state, State::Running(_))))?;
        for info in found {
            match Assignment::load(&self.node.dirs.state, &info.id) {
                Ok(assignment) => {
                    let assignment = Arc::new(assignment);
                    self.restored.insert(info.id.clone(), assignment.clone());
                    self.spawn(info.id.clone(), Some(assignment), Some(info));
                }
                Err(e) => {
                    tracing::warn!(container = info.id, "no saved spec: {e:#}");
                    self.unknown.push(info);
                }
            }
        }
        Ok(())
    }

    fn spawn(&mut self, id: String, wanted: Option<Arc<Assignment>>, existing: Option<atellar_runtime::Info>) {
        let (container, handle) = Container::new(self.node.clone(), id.clone(), wanted.clone(), existing);
        let mut containers = self.containers.0.lock().unwrap();
        let task = self.tasks.spawn(container.run());
        containers.insert(id, Running { handle, task, last: wanted });
    }

    /// Reconciles until shutdown; containers keep running after it.
    pub async fn run(mut self, shutdown: CancellationToken) {
        let mut tick = interval(TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let due = self.repairs.due();
            tokio::select! {
                () = shutdown.cancelled() => break,
                _ = tick.tick() => {}
                () = self.manager.wake.notified() => {}
                what = self.node.network.altered(), if self.desired.is_some() => {
                    tracing::warn!("somebody changed {what}: setting it right");
                    self.repairs.changed(Instant::now());
                }
                () = sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {}
                Some(ended) = self.tasks.join_next() => {
                    if let Err(e) = ended {
                        tracing::error!("container task: {e}");
                    }
                    // A container that is wanted again gets a new task.
                    self.containers.0.lock().unwrap().retain(|_, running| !running.task.is_finished());
                }
            }
            self.reconcile().await;
        }
        // Without their handles the tasks end and leave the containers alone.
        self.containers.0.lock().unwrap().clear();
        let ended = async { while self.tasks.join_next().await.is_some() {} };
        if timeout(END_TIMEOUT, ended).await.is_err() {
            self.tasks.shutdown().await;
        }
    }

    async fn reconcile(&mut self) {
        let health = self.node.network.health().await;
        self.manager.health.send_replace(health);
        if let Some(items) = self.manager.take_desired() {
            let mut desired = Desired::new(&items);
            let data = std::mem::take(&mut desired.data);
            self.node.data.send_if_modified(|current| {
                let changed = *current != data;
                if changed {
                    *current = data;
                }
                changed
            });
            self.manager.set_nodes(std::mem::take(&mut desired.nodes), &self.node.dirs);
            self.desired = Some(desired);
        }
        let fenced = self.manager.fenced();
        let mut wanted = self.desired.as_ref().map_or(&self.restored, |d| &d.containers).clone();
        wanted.retain(|_, a| !(fenced && a.movable()));
        self.assign(wanted);
        let Some(mut network) = self.desired.as_ref().map(|d| d.network.clone()) else { return };
        self.assign_unknown();
        for (id, running) in &*self.containers.0.lock().unwrap() {
            // Containers being removed keep their network until they are gone.
            network.include(id, running.last.as_deref());
        }
        let now = Instant::now();
        let applied = self.applied.as_ref();
        let repair = self.repairs.due().is_some_and(|due| due <= now)
            || applied.is_none_or(|(_, at)| at.elapsed() >= RESYNC_EVERY);
        if !repair && applied.is_some_and(|(last, _)| *last == network) {
            return;
        }
        let result = self.node.network.apply(&network, repair).await;
        if repair {
            self.repairs.repaired(Instant::now());
        }
        self.applied = match result {
            Ok(()) => Some((network, now)),
            Err(e) => {
                tracing::warn!("network: {e:#}");
                None
            }
        };
    }

    /// Tells every container what it is wanted as and starts the missing ones.
    fn assign(&mut self, mut wanted: HashMap<String, Arc<Assignment>>) {
        for (id, running) in &mut *self.containers.0.lock().unwrap() {
            let assignment = wanted.remove(id);
            if assignment.is_some() {
                running.last.clone_from(&assignment);
            }
            running.handle.wanted.send_if_modified(|current| {
                let changed = *current != assignment;
                if changed {
                    *current = assignment;
                }
                changed
            });
        }
        for (id, assignment) in wanted {
            self.spawn(id, Some(assignment), None);
        }
    }

    /// Removes what runs without a saved spec and is not wanted. A wanted one was
    /// created again: how it ran is not known.
    fn assign_unknown(&mut self) {
        for info in std::mem::take(&mut self.unknown) {
            let known = self.containers.0.lock().unwrap().contains_key(&info.id);
            if !known {
                self.spawn(info.id.clone(), None, Some(info));
            }
        }
    }
}
