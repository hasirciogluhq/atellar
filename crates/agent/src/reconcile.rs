//! Makes the node match the last complete state from the Manager: a task for
//! every container, wanted or being removed, and the network.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use atellar_runtime::Exit;
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use tokio_util::sync::CancellationToken;

use crate::container::{Container, Handle, KEY_LABEL, Node};
use crate::desired::{self, Assignment, Desired};
use crate::fence::Fence;
use crate::manager::Manager;

/// Paces peer health reports and fencing, and tries again what failed.
/// Everything else is acted on as it happens.
const TICK: Duration = Duration::from_secs(5);
/// How often the network is applied without a change, for changes of the host's
/// default routes.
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
    node: Arc<Node>,
    manager: Arc<Manager>,
    pub containers: Containers,
    tasks: JoinSet<()>,
    fence: Fence,
    /// `None` before the first sync: what runs is kept as it is.
    desired: Option<Desired>,
    /// What runs on the node without a saved spec; the first sync decides.
    unknown: Vec<atellar_runtime::Info>,
    /// The network last applied without an error, and when.
    applied: Option<(desired::Network, Instant)>,
}

impl Reconciler {
    pub fn new(node: Arc<Node>, manager: Arc<Manager>) -> Self {
        Self {
            node,
            manager,
            containers: Containers::default(),
            tasks: JoinSet::new(),
            fence: Fence::new(Instant::now()),
            desired: None,
            unknown: Vec::new(),
            applied: None,
        }
    }

    /// Takes over what runs on the node before the Manager is reachable:
    /// containers with a saved spec go on under a task, the others are removed
    /// once the Manager's state arrives.
    pub async fn restore(&mut self) -> Result<()> {
        for info in self.node.runtime.list().await? {
            if !info.labels.contains_key(KEY_LABEL) {
                continue;
            }
            match Assignment::load(&self.node.dirs.state, &info.id) {
                Ok(assignment) => self.spawn(info.id.clone(), Some(assignment.into()), Some(info)),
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
            tokio::select! {
                () = shutdown.cancelled() => break,
                _ = tick.tick() => {}
                () = self.manager.wake.notified() => {}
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
        self.fence.observe(Instant::now(), self.manager.up(), &health);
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
            self.desired = Some(desired);
        }
        let Some(desired) = &self.desired else { return };

        let fenced = self.fence.fenced(Instant::now());
        let mut wanted = desired.containers.clone();
        wanted.retain(|_, a| !(fenced && a.movable()));
        let mut network = desired.network.clone();
        self.assign(wanted);
        for (id, running) in &*self.containers.0.lock().unwrap() {
            // Containers being removed keep their network until they are gone.
            network.include(id, running.last.as_deref());
        }
        let applied = self.applied.as_ref();
        if applied.is_some_and(|(last, at)| *last == network && at.elapsed() < RESYNC_EVERY) {
            return;
        }
        self.applied = match self.node.network.apply(&network).await {
            Ok(()) => Some((network, Instant::now())),
            Err(e) => {
                tracing::warn!("network: {e:#}");
                None
            }
        };
    }

    /// Tells every container what it is wanted as, starts the missing ones and
    /// removes the unknown ones.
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
        for info in std::mem::take(&mut self.unknown) {
            // A wanted one is created again: how it runs is not known.
            if !wanted.contains_key(&info.id) {
                self.spawn(info.id.clone(), None, Some(info));
            }
        }
        for (id, assignment) in wanted {
            self.spawn(id, Some(assignment), None);
        }
    }
}
