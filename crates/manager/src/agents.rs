//! The streams of the agents, one per node.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use atellar_api::{ResourceKind, system_time, timestamp, v1};
use atellar_store::Result;
use atellar_stream::Mirror;
use connectrpc::{InboundStream, ServiceResult, ServiceStream};
use futures::StreamExt;
use tokio::sync::mpsc;
use tokio::time::Instant;
use v1::__buffa::oneof::{agent_message, agent_update};

use crate::connection::Connection;
use crate::controller::{DEFAULT_LEASE, Member};
use crate::feeds;
use crate::hub::message;
use crate::manager::Manager;
use crate::view::named;

/// A heartbeat alone is written to the store this often; node states use the
/// one in memory.
const WRITE_HEARTBEAT_EVERY: Duration = Duration::from_secs(60);

/// How many answers are remembered until they arrived.
const MAX_PONGS: usize = 16;

/// The open stream of one node's agent.
pub struct Agent {
    pub node: String,
    /// The address it connects from.
    pub observed: Option<IpAddr>,
    pub connection: Connection<v1::AgentUpdate>,
    /// Set after its first full report. It gets no desired state before, so a
    /// Manager that lost its state can adopt containers and not remove them.
    pub reported: AtomicBool,
    pongs: Mutex<Pongs>,
    /// The IDs of the log requests it serves.
    logs: Mutex<HashSet<String>>,
    to_hub: mpsc::Sender<v1::ManagerMessage>,
}

/// The answers to the pings of one stream.
#[derive(Default)]
struct Pongs {
    pinged: bool,
    /// The ping, the time and the lease of those not known to have arrived.
    sent: VecDeque<(u64, Instant, Duration)>,
}

impl AsRef<Connection<v1::AgentUpdate>> for Agent {
    fn as_ref(&self) -> &Connection<v1::AgentUpdate> {
        &self.connection
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        for id in self.logs.get_mut().unwrap().drain() {
            let _ = self.to_hub.try_send(log_failed(id, not_connected(&self.node)));
        }
    }
}

impl Agent {
    /// Forwards a log request or its cancellation; false when the agent does
    /// not take it.
    fn request_log(&self, request: v1::LogRequest) -> bool {
        let mut logs = self.logs.lock().unwrap();
        if request.cancel {
            logs.remove(&request.id);
        } else {
            logs.insert(request.id.clone());
        }
        let id = request.id.clone();
        let sent = self.connection.out.try_send(update(request)).is_ok();
        if !sent {
            logs.remove(&id);
        }
        sent
    }
}

fn update(msg: impl Into<agent_update::Msg>) -> v1::AgentUpdate {
    v1::AgentUpdate { msg: Some(msg.into()), ..Default::default() }
}

fn log_failed(id: String, error: String) -> v1::ManagerMessage {
    message(v1::LogData { id, error, done: true, ..Default::default() })
}

fn not_connected(node: &str) -> String {
    format!("node {node} is not connected")
}

impl Manager {
    /// Serves a node's agent, whose stream replaces an earlier one.
    pub fn sync_agent(
        self: Arc<Self>,
        node: String,
        observed: Option<IpAddr>,
        mut messages: InboundStream<v1::AgentMessage>,
    ) -> ServiceResult<ServiceStream<v1::AgentUpdate>> {
        tracing::info!(node, from = ?observed, "agent connected");
        let (connection, queued) = Connection::new(self.stop.child_token());
        let agent = Arc::new(Agent {
            node: node.clone(),
            observed,
            connection,
            reported: AtomicBool::new(false),
            pongs: Mutex::default(),
            logs: Mutex::default(),
            to_hub: self.to_hub.clone(),
        });
        let old = self.live().agents.insert(node, Arc::downgrade(&agent));
        if let Some(old) = old.and_then(|old| old.upgrade()) {
            old.connection.cancel.cancel();
        }
        self.connected.notify_one();
        let reader = agent.clone();
        let read = async move {
            let mut state = Mirror::default();
            while let Some(message) = messages.next().await {
                self.handle(&reader, &mut state, message?.to_owned_message()).await;
                if state.synced() && !reader.reported.swap(true, Ordering::Relaxed) {
                    self.changed();
                }
            }
            Ok(())
        };
        Connection::serve(agent, queued, update, read)
    }

    async fn handle(&self, agent: &Agent, state: &mut Mirror, received: v1::AgentMessage) {
        use agent_message::Msg;
        match received.msg {
            Some(Msg::State(changes)) => {
                for reported in state.apply(*changes) {
                    let result = match reported.put.as_ref().and_then(|r| r.kind.as_ref()) {
                        Some(ResourceKind::Node(node)) => self.node_report(agent, &node.status).await,
                        Some(ResourceKind::Container(c)) => self.container_report(&agent.node, c).await,
                        _ => Ok(()),
                    };
                    if let Err(e) = result {
                        tracing::warn!(node = agent.node, key = reported.key, "agent state: {e:#}");
                    }
                }
            }
            Some(Msg::PeerHealth(health)) => {
                let changed = self.live().facts.report(&agent.node, *health);
                if changed {
                    self.changed();
                }
            }
            Some(Msg::Ping(ping)) => self.answer_ping(agent, &ping),
            Some(Msg::Event(mut event)) => {
                self.name.clone_into(&mut event.cluster);
                self.send_to_hub(message(*event));
            }
            Some(Msg::Flows(flows)) => self.send_to_hub(message(*flows)),
            Some(Msg::Log(data)) => {
                if data.done {
                    agent.logs.lock().unwrap().remove(&data.id);
                }
                self.send_to_hub(message(*data));
            }
            None => {}
        }
    }

    /// Answers a ping with the lease of the node, if it may have one.
    fn answer_ping(&self, agent: &Agent, ping: &v1::Ping) {
        let now = Instant::now();
        let stored = self.cluster.get::<v1::Node>("", &agent.node).map_or(0, |n| n.status.lease_seconds);
        let stored = Duration::from_secs(stored.max(0) as u64);
        let mut pongs = agent.pongs.lock().unwrap();
        pongs.pinged = true;
        let mut arrived = None;
        while let Some((id, sent, lease)) = pongs.sent.pop_front_if(|(id, ..)| *id <= ping.answered) {
            arrived = (id == ping.answered).then_some((sent, lease));
        }
        let mut live = self.live();
        let wanted = live.lease.unwrap_or(stored);
        let Some(liveness) = &mut live.liveness else { return };
        let may = liveness.ping(&agent.node, arrived.map(|(sent, _)| sent), &ping.peers, now);
        // A longer lease is stored first, for the next Manager.
        let lease = if may { wanted.min(stored) } else { Duration::ZERO };
        if stored > wanted && arrived.is_some_and(|(_, l)| l == wanted) && pongs.sent.iter().all(|p| p.2 <= wanted) {
            live.shortened.insert(agent.node.clone(), wanted);
        }
        drop(live);
        pongs.sent.push_back((ping.id, now, lease));
        if pongs.sent.len() > MAX_PONGS {
            pongs.sent.pop_front();
        }
        let pong = v1::Pong { id: ping.id, lease_seconds: lease.as_secs() as i32, ..Default::default() };
        // The agent asks again.
        let _ = agent.connection.out.try_send(update(pong));
    }

    /// The nodes whose state or lease in the cluster is not right any more, as
    /// they should be.
    pub fn check_nodes(&self) -> Vec<(String, v1::NodeStatus)> {
        let nodes = self.cluster.list::<v1::Node>();
        let (now, clock) = (Instant::now(), SystemTime::now());
        let age = |t| clock.duration_since(system_time(t)).unwrap_or_default();
        // An agent that does not ping yet is there as long as its stream.
        let mut quiet: Vec<_> = self.live().agents.values().filter_map(|a| a.upgrade()).collect();
        quiet.retain(|a| !a.pongs.lock().unwrap().pinged);
        let mut live = self.live();
        let Some(liveness) = &mut live.liveness else { return Vec::new() };
        for agent in quiet {
            liveness.heard(&agent.node, now);
        }
        let lease = |n: &v1::Node| Duration::from_secs(n.status.lease_seconds.max(0) as u64);
        let members = nodes.iter().map(|n| Member {
            name: &n.meta.name,
            state: n.status.state.as_known().unwrap_or_default(),
            age: age(&n.meta.create_time),
            reported: age(&n.status.last_heartbeat),
            lease: Some(lease(n)).filter(|l| !l.is_zero()).unwrap_or(DEFAULT_LEASE),
        });
        let verdicts: HashMap<_, _> = liveness.check(members.collect(), now).into_iter().collect();
        let changed = nodes.iter().filter_map(|n| {
            let verdict = verdicts[n.meta.name.as_str()];
            // It gets shorter when the node has a shorter one.
            let shortened = live.shortened.get(&n.meta.name).copied().filter(|l| Some(*l) == live.lease);
            let longest = shortened.unwrap_or_else(|| lease(n).max(live.lease.unwrap_or_default()));
            let status = v1::NodeStatus {
                state: verdict.state.into(),
                unreachable: verdict.unreachable,
                lease_seconds: longest.as_secs() as i32,
                ..v1::NodeStatus::clone(&n.status)
            };
            (status != *n.status).then(|| (n.meta.name.clone(), status))
        });
        changed.collect()
    }

    /// Merges what the agent knows about its node; state, backbone IP and
    /// reachability are the Manager's.
    async fn node_report(&self, agent: &Agent, reported: &v1::NodeStatus) -> Result<()> {
        let now = SystemTime::now();
        let (public, nat_endpoints) = {
            let live = self.live();
            (live.facts.public.get(&agent.node).copied(), live.facts.nat_endpoints(&agent.node))
        };
        let text = |a: Option<IpAddr>| a.map(|a| a.to_string()).unwrap_or_default();
        // What this replica has not found out yet stays as the last one left it.
        let merge = |node: &mut v1::Node| {
            let old = &node.status;
            let mut new = v1::NodeStatus {
                state: old.state,
                unreachable: old.unreachable,
                lease_seconds: old.lease_seconds,
                backbone_ip: old.backbone_ip.clone(),
                allocated: old.allocated.clone(),
                last_heartbeat: old.last_heartbeat.clone(),
                observed_ip: text(agent.observed),
                public_ip: public.map_or_else(|| old.public_ip.clone(), text),
                nat_endpoints: nat_endpoints.clone().unwrap_or_else(|| old.nat_endpoints.clone()),
                ..reported.clone()
            };
            let written = system_time(&old.last_heartbeat);
            let stale = now.duration_since(written).is_ok_and(|age| age > WRITE_HEARTBEAT_EVERY);
            if !stale && new == **old {
                return false;
            }
            if stale {
                new.last_heartbeat = timestamp(now).into();
            }
            node.status = new.into();
            true
        };
        self.cluster.mutate("", &agent.node, merge).await.map(drop)
    }

    /// Stores a container's runtime status. One the Manager does not know is
    /// kept for the reconcile loop if the Manager lost its state, otherwise it
    /// is left for the agent to remove, as is one that was placed on another
    /// node.
    async fn container_report(&self, node: &str, c: &v1::Container) -> Result<()> {
        let (namespace, name) = named(&c.meta);
        let merge = |old: &mut v1::Container| {
            let new = v1::ContainerStatus {
                cluster: old.status.cluster.clone(),
                node: old.status.node.clone(),
                ipv4: old.status.ipv4.clone(),
                public_addresses: old.status.public_addresses.clone(),
                ipv6: old.status.ipv6.clone(),
                alias_ipv4: old.status.alias_ipv4.clone(),
                alias_ipv6: old.status.alias_ipv6.clone(),
                ready_change_time: if (old.status.ready, old.status.restarts) == (c.status.ready, c.status.restarts) {
                    old.status.ready_change_time.clone()
                } else {
                    timestamp(SystemTime::now()).into()
                },
                ..v1::ContainerStatus::clone(&c.status)
            };
            let changed = old.status.node == node && new != *old.status;
            if changed {
                old.status = new.into();
            }
            changed
        };
        if self.cluster.mutate(namespace, name, merge).await? || self.cluster.was_deleted(namespace, name).await? {
            return Ok(());
        }
        if let Some(lost) = self.live().restored.get_mut(node) {
            let mut c = c.clone();
            feeds::remove_access(&mut c);
            lost.insert(format!("{namespace}/{name}"), c);
        }
        Ok(())
    }

    /// Forwards a log request of the Hub to the agent of the container's node,
    /// or its cancellation to the agent that serves it.
    pub fn route_log(&self, request: v1::LogRequest) {
        if request.cancel {
            let agents: Vec<_> = self.live().agents.values().filter_map(|a| a.upgrade()).collect();
            if let Some(agent) = agents.iter().find(|a| a.logs.lock().unwrap().contains(&request.id)) {
                agent.request_log(request);
            }
            return;
        }
        let id = request.id.clone();
        let error = match self.cluster.get::<v1::Container>(&request.namespace, &request.name) {
            None => "container is not known to its Manager".to_owned(),
            Some(c) if c.status.node.is_empty() => "container has no node yet".to_owned(),
            Some(c) => {
                let node = &c.status.node;
                let agent = self.live().agents.get(node).and_then(|a| a.upgrade());
                if agent.is_some_and(|agent| agent.request_log(request)) {
                    return;
                }
                not_connected(node)
            }
        };
        self.send_to_hub(log_failed(id, error));
    }
}
