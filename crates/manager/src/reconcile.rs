//! The reconcile loop: brings the cluster to what the Hub wants and tells
//! agents, workloads and the Hub about it.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use atellar_api::v1::{self, NodeState};
use atellar_api::{domain_id, resource};
use atellar_stream::{Items, object_key};
use atellar_topology::{Output, Planner};
use futures::{StreamExt, TryStreamExt, stream};
use tokio::time::{Instant, MissedTickBehavior, interval, sleep};

use crate::agents::Agent;
use crate::cluster::addresses;
use crate::control::{control, job_key, run_cron_jobs};
use crate::controller::{DEFAULT_LEASE, adopt, movable};
use crate::feeds::{self, Feeds, up};
use crate::grants::Granted;
use crate::hub::allocate_block;
use crate::manager::Manager;
use crate::paths::plan_input;
use crate::place::{Pools, id, pending, public_addresses, schedule};
use crate::view::{Hub, View, named};

/// Pause between passes while a Deployment rolls out.
const ROLLOUT_EVERY: Duration = Duration::from_secs(1);
/// Passes also run without changes: CronJobs and hole punching depend on time.
const RESYNC_EVERY: Duration = Duration::from_secs(5);
/// The pause after a pass, which coalesces the changes of a burst, is as long
/// as the pass took, within these limits.
const MIN_PAUSE: Duration = Duration::from_millis(10);
const MAX_PAUSE: Duration = Duration::from_millis(100);

/// How long after the Hub's state is complete a Manager that lost its own waits
/// for its nodes to report: until then it replaces no containers, and does not
/// make the Hub drop the ones it has not heard about yet.
const REPORT_GRACE: Duration = Duration::from_secs(30);

/// How many objects are written at the same time.
const WRITERS: usize = 16;

pub struct Reconciler {
    manager: Arc<Manager>,
    /// Since when the Hub's state is complete.
    synced: Option<Instant>,
    /// The next pass looks at everything, not only at what changed.
    full: bool,
    /// The Hub's objects, ordered by key.
    hub: Vec<Arc<v1::Resource>>,
    /// Blocks the Hub granted and its feed may not have yet.
    granted: Vec<v1::IPBlock>,
    planner: Planner,
    /// The status of every Job by [`job_key`]. The Hub's copy is what was sent
    /// to it a while ago.
    jobs: HashMap<String, v1::JobStatus>,
    /// A rollout waits for time to pass.
    rolling: bool,
    /// The stream form of the containers by ID, made again only for changed
    /// ones.
    forms: HashMap<String, (Arc<v1::Container>, Arc<v1::Resource>)>,
}

impl Reconciler {
    pub fn new(manager: Arc<Manager>) -> Self {
        Self {
            manager,
            synced: None,
            full: true,
            hub: Vec::new(),
            granted: Vec::new(),
            planner: Planner::default(),
            jobs: HashMap::new(),
            rolling: false,
            forms: HashMap::new(),
        }
    }

    /// Runs a pass right after a change, and now and then without one.
    pub async fn run(mut self) -> Result<Infallible> {
        let mut resync = interval(RESYNC_EVERY);
        resync.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut failed = false;
        loop {
            tokio::select! {
                // What failed is tried again with the next tick.
                () = self.manager.wake.notified(), if !failed => {}
                _ = resync.tick() => self.full = true,
                () = sleep(ROLLOUT_EVERY), if self.rolling && !failed => {}
            }
            let start = Instant::now();
            let result = self.pass().await;
            failed = result.is_err();
            if let Err(e) = result {
                tracing::warn!("reconcile: {e:#}");
            }
            sleep(start.elapsed().clamp(MIN_PAUSE, MAX_PAUSE)).await;
        }
    }

    async fn pass(&mut self) -> Result<()> {
        let manager = self.manager.clone();
        let cluster = &manager.cluster;
        cluster.refresh().await?;
        let (synced, facts, agents, workloads) = {
            let mut live = manager.live();
            if std::mem::take(&mut live.hub_changed) {
                let mut items: Vec<_> = live.hub.items().iter().collect();
                items.sort_unstable_by_key(|(key, _)| *key);
                self.hub = items.into_iter().map(|(_, r)| r.clone()).collect();
                self.full = true;
            }
            self.full |= std::mem::take(&mut live.changed);
            live.agents.retain(|_, a| a.strong_count() > 0);
            live.workloads.retain(|w| w.strong_count() > 0);
            // Taken before the containers are read, which then include those
            // of the agents' reports.
            let agents = live.agents.values().filter_map(|a| a.upgrade());
            let agents: Vec<_> = agents.filter(|a| a.reported.load(Ordering::Relaxed)).collect();
            let workloads: Vec<_> = live.workloads.iter().filter_map(|w| w.upgrade()).collect();
            (live.hub_synced, live.facts.clone(), agents, workloads)
        };
        let now = SystemTime::now();
        let hub = Hub::new(&self.hub);

        if synced {
            sync_nodes(&manager, &hub).await?;
        }
        if synced {
            manager.live().lease = Some(hub.lease.unwrap_or(DEFAULT_LEASE));
        }
        update_nodes(&manager).await?;
        let nodes = cluster.list::<v1::Node>();
        for agent in agents.iter().filter(|_| synced) {
            let lost = manager.live().restored.remove(&agent.node).unwrap_or_default();
            adopt_all(&manager, &hub, &nodes, &agent.node, lost.into_values().collect()).await?;
        }
        let waited = synced && self.synced.get_or_insert_with(Instant::now).elapsed() > REPORT_GRACE;
        let restored: HashSet<_> = manager.live().restored.keys().cloned().collect();
        let missing = nodes.iter().any(|n| n.status.state != NodeState::Lost && restored.contains(&n.meta.name));
        let synced = synced && (waited || !missing);
        evict(&manager, &nodes, synced).await?;

        let mut statuses = Items::new();
        let mut created = Vec::new();
        if synced {
            let local = cluster.list::<v1::Job>();
            let confirmed: HashSet<_> = hub.jobs.iter().map(|j| named(&j.meta)).collect();
            let mut jobs: Vec<Cow<'_, v1::Job>> = hub.jobs.iter().map(|j| Cow::Borrowed(*j)).collect();
            jobs.extend(local.iter().filter(|j| !confirmed.contains(&named(&j.meta))).map(|j| Cow::Borrowed(&**j)));
            for j in &mut jobs {
                if let Some(status) = self.jobs.get(&job_key(&j.meta)).filter(|s| **s != *j.status) {
                    j.to_mut().status = status.clone().into();
                }
            }
            for job in run_cron_jobs(&manager.name, &hub, &mut jobs, now, &mut statuses) {
                cluster.create(job).await?;
            }
            let kept: HashSet<_> = jobs.iter().map(|j| named(&j.meta)).collect();
            for (namespace, name) in local.iter().map(|j| named(&j.meta)) {
                if confirmed.contains(&(namespace, name)) || !kept.contains(&(namespace, name)) {
                    cluster.delete::<v1::Job>(namespace, name).await?;
                }
            }
            let containers = cluster.list::<v1::Container>();
            let key = &manager.access.cluster_key;
            let wanted = control(&manager.name, &hub, key, &nodes, &containers, &jobs, now);
            statuses.extend(wanted.statuses);
            self.jobs = wanted.jobs;
            self.rolling = wanted.rolling;
            for c in wanted.update {
                cluster.update(c).await?;
            }
            delete(&manager, wanted.delete).await?;
            created = wanted.create;
        }

        let containers = cluster.list::<v1::Container>();
        place(&manager, &hub, &nodes, &containers, created, &mut self.granted, now).await?;

        let changes = cluster.changes();
        let nodes = cluster.list::<v1::Node>();
        let containers = cluster.list::<v1::Container>();
        let mut old = std::mem::take(&mut self.forms);
        let forms: Vec<Arc<v1::Resource>> = containers
            .iter()
            .map(|c| {
                let form = old.remove(&c.meta.id).filter(|(old, _)| Arc::ptr_eq(old, c)).map(|(_, form)| form);
                let form = form.unwrap_or_else(|| resource(v1::Container::clone(c)).into());
                self.forms.insert(c.meta.id.clone(), (c.clone(), form.clone()));
                form
            })
            .collect();
        let view = View::new(&manager.name, &hub, &nodes, &containers);
        if !self.full && !changes.wide {
            // Only the status of some containers changed, which concerns their
            // own nodes and the Hub.
            for (key, status) in statuses {
                manager.up.put(&key, status);
            }
            let changed = containers
                .iter()
                .zip(&forms)
                .filter(|(c, _)| changes.containers.contains(&(c.meta.namespace.clone(), c.meta.name.clone())));
            for (c, form) in changed {
                let key = object_key("containers", &c.meta);
                manager.up.put(&key, form.clone());
                let agent = agents.iter().find(|a| a.node == c.status.node);
                if let Some(agent) = agent.filter(|a| a.connection.filled.initialized()) {
                    agent.connection.feed.put(&key, feeds::container(c, form, &view, &manager.access, now));
                }
            }
            return Ok(());
        }

        // Without the Hub's paths the plan is not one to continue from.
        let planner = if synced { &mut self.planner } else { &mut Planner::default() };
        let plan: Output = planner.plan(&plan_input(&view, &facts, now));
        let mut items = up(&view, &forms, &plan);
        items.extend(statuses);
        manager.up.sync("", items);
        if synced && (waited || all_reported(&nodes, &agents)) {
            let _ = manager.up_ready.set(());
        }
        // Until the state is complete agents and workloads keep running
        // on what they have.
        if synced {
            let feeds = Feeds::new(&view, &forms, &plan, &manager.access, now);
            for agent in agents {
                agent.connection.feed.sync("", feeds.agent(&agent.node));
                let _ = agent.connection.filled.set(());
            }
            for workload in workloads {
                workload.connection.feed.sync("", feeds.workload(&workload.kinds));
                let _ = workload.connection.filled.set(());
            }
        }
        self.full = false;
        Ok(())
    }
}

/// Makes the nodes those the Hub has: restores the ones the store lost (a
/// restart without a database), copies what operators set in the Hub and
/// removes the ones deleted there.
async fn sync_nodes(manager: &Manager, hub: &Hub<'_>) -> Result<()> {
    let cluster = &manager.cluster;
    let nodes = cluster.list::<v1::Node>();
    let known: HashSet<&str> = nodes.iter().map(|n| n.meta.name.as_str()).collect();
    for (name, node) in hub.nodes.iter().filter(|(name, n)| n.cluster == manager.name && !known.contains(*name)) {
        let meta = v1::Meta { name: (*name).to_owned(), labels: node.meta.labels.clone(), ..Default::default() };
        manager.live().restored.insert((*name).to_owned(), HashMap::new());
        cluster.create(v1::Node { meta: meta.into(), ..v1::Node::clone(node) }).await?;
    }
    for node in &nodes {
        let name = &node.meta.name;
        if let Some(wanted) = hub.nodes.get(name.as_str()) {
            manager.live().joined.remove(name);
            let copy = |node: &mut v1::Node| {
                let changed = node.meta.labels != wanted.meta.labels || node.unschedulable != wanted.unschedulable;
                node.meta.get_or_insert_default().labels.clone_from(&wanted.meta.labels);
                node.unschedulable = wanted.unschedulable;
                changed
            };
            cluster.mutate("", name, copy).await?;
        } else if !manager.live().joined.contains(name) {
            tracing::info!(node = name, "node removed by the Hub");
            // Its token stops working with this.
            cluster.delete::<v1::Node>("", name).await?;
            let mut live = manager.live();
            if let Some(agent) = live.agents.remove(name).and_then(|a| a.upgrade()) {
                agent.connection.cancel.cancel();
            }
            live.restored.remove(name);
            live.shortened.remove(name);
            if let Some(liveness) = &mut live.liveness {
                liveness.forget(name);
            }
            live.facts.forget(name);
        }
    }
    Ok(())
}

/// Stores the containers of a node again that the store lost, except those the
/// Hub does not know and those whose address another one has; the agent removes
/// them.
async fn adopt_all(
    manager: &Manager,
    hub: &Hub<'_>,
    nodes: &[Arc<v1::Node>],
    node: &str,
    lost: Vec<v1::Container>,
) -> Result<()> {
    let Some(node) = nodes.iter().find(|n| n.meta.name == node) else { return Ok(()) };
    let cluster = &manager.cluster;
    let domain = |c: &v1::Container| hub.namespaces.get(c.meta.namespace.as_str()).map(|ns| domain_id(ns));
    let mut used: HashSet<_> = HashSet::new();
    for c in cluster.list::<v1::Container>() {
        used.extend(addresses(&c).map(|a| (domain(&c), a)));
    }
    for reported in lost {
        let (namespace, name) = named(&reported.meta);
        let adopted = adopt(&manager.name, hub, node, &reported);
        let adopted = adopted.filter(|c| addresses(c).all(|a| used.insert((domain(c), a))));
        match adopted {
            None => tracing::warn!(node = node.meta.name, namespace, name, "the Hub does not know this container"),
            Some(c) => {
                if cluster.create(c).await? {
                    tracing::info!(node = node.meta.name, namespace, name, "adopted container");
                }
            }
        }
    }
    Ok(())
}

/// Stores the states of the nodes and the leases they may hold.
async fn update_nodes(manager: &Manager) -> Result<()> {
    for (name, wanted) in manager.check_nodes() {
        let set = |node: &mut v1::Node| {
            let status = node.status.get_or_insert_default();
            if status.state != wanted.state {
                tracing::info!(node = name, state = ?wanted.state, "node state");
            }
            (status.state, status.unreachable) = (wanted.state, wanted.unreachable);
            status.lease_seconds = wanted.lease_seconds;
            true
        };
        manager.cluster.mutate("", &name, set).await?;
    }
    Ok(())
}

/// Deletes the containers that cannot stay where they are, so their controllers
/// replace them: movable ones of lost nodes, and those of removed nodes once
/// the Hub's state is complete.
async fn evict(manager: &Manager, nodes: &[Arc<v1::Node>], synced: bool) -> Result<()> {
    let states: HashMap<&str, _> = nodes.iter().map(|n| (n.meta.name.as_str(), n.status.state)).collect();
    let containers = manager.cluster.list::<v1::Container>();
    let gone = containers.iter().map(|c| &**c).filter(|c| match states.get(c.status.node.as_str()) {
        Some(state) => *state == NodeState::Lost && movable(c),
        None => synced && !c.status.node.is_empty(),
    });
    delete(manager, gone.collect()).await
}

async fn delete(manager: &Manager, containers: Vec<&v1::Container>) -> Result<()> {
    let deletes = containers.into_iter().map(|c| {
        let (namespace, name) = named(&c.meta);
        manager.cluster.delete_container(namespace, name)
    });
    Ok(stream::iter(deletes.collect::<Vec<_>>()).buffer_unordered(WRITERS).try_collect().await?)
}

/// Gives pending containers a node and addresses and stores them with the new
/// ones.
async fn place(
    manager: &Manager,
    hub: &Hub<'_>,
    nodes: &[Arc<v1::Node>],
    containers: &[Arc<v1::Container>],
    created: Vec<v1::Container>,
    granted: &mut Vec<v1::IPBlock>,
    now: SystemTime,
) -> Result<()> {
    let (waiting, placed): (Vec<_>, Vec<_>) = containers.iter().cloned().partition(|c| pending(c));
    let mut next: Vec<_> = waiting.iter().map(|c| v1::Container::clone(c)).chain(created).collect();
    let blocked = schedule(hub, nodes, &placed, &mut next);
    let free = |c: &v1::Container| !blocked.contains(&id(c));
    let exposed = Granted::new(hub);
    let mut without_alias: Vec<_> =
        placed.iter().filter(|c| exposed.needs_alias(c)).map(|c| v1::Container::clone(c)).collect();
    if !without_alias.is_empty() || next.iter().any(|c| !c.status.node.is_empty() && pending(c) && free(c)) {
        let cooling = manager.cluster.cooling().await?;
        let mut pools = Pools::new(&manager.name, hub, granted, &placed, cooling);
        let grow = |namespace, family| allocate_block(manager, namespace, family);
        for c in next.iter_mut().filter(|c| free(c)) {
            pools.assign(c, now, grow).await;
        }
        for c in without_alias.iter_mut().chain(next.iter_mut().filter(|c| exposed.needs_alias(c))) {
            pools.assign_alias(c, now, grow).await;
        }
    }
    for c in &without_alias {
        let set = |old: &mut v1::Container| {
            let status = old.status.get_or_insert_default();
            status.alias_ipv4.clone_from(&c.status.alias_ipv4);
            status.alias_ipv6.clone_from(&c.status.alias_ipv6);
            !c.status.alias_ipv4.is_empty()
        };
        manager.cluster.mutate(&c.meta.namespace, &c.meta.name, set).await?;
    }
    for c in &mut next {
        let addresses = public_addresses(hub, nodes, c);
        c.status.get_or_insert_default().public_addresses = addresses;
    }
    for c in &placed {
        let addresses = public_addresses(hub, nodes, c);
        if c.status.public_addresses != addresses {
            let set = |c: &mut v1::Container| {
                c.status.get_or_insert_default().public_addresses.clone_from(&addresses);
                true
            };
            manager.cluster.mutate(&c.meta.namespace, &c.meta.name, set).await?;
        }
    }
    // What changed or was taken meanwhile is left to the next pass.
    let writes = next.into_iter().enumerate().map(|(i, c)| {
        let old = waiting.get(i);
        async move {
            match old {
                None => manager.cluster.create(c).await,
                Some(old) if **old != c => manager.cluster.update(c).await,
                Some(_) => Ok(true),
            }
        }
    });
    Ok(stream::iter(writes.collect::<Vec<_>>()).buffer_unordered(WRITERS).try_for_each(|_| async { Ok(()) }).await?)
}

fn all_reported(nodes: &[Arc<v1::Node>], agents: &[Arc<Agent>]) -> bool {
    let reported: HashSet<&str> = agents.iter().map(|a| a.node.as_str()).collect();
    nodes.iter().all(|n| reported.contains(n.meta.name.as_str()))
}
