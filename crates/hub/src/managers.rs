//! The sync streams of the Managers.

use std::sync::Arc;
use std::time::SystemTime;

use atellar_api::{timestamp, v1};
use atellar_store::Result;
use atellar_stream::{Feed, Mirror};
use connectrpc::{ConnectError, InboundStream, ServiceResult, ServiceStream};
use futures::StreamExt;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use v1::__buffa::oneof::{hub_update, manager_message};

use crate::Hub;

/// How many messages besides the feed may wait for a slow Manager.
const QUEUE: usize = 64;

/// The open stream of one cluster's Manager.
pub struct Connection {
    pub(crate) cluster: String,
    pub(crate) feed: Feed,
    /// Notified when the feed is complete.
    pub(crate) filled: Notify,
    /// Messages that are not part of the feed.
    out: mpsc::Sender<v1::HubUpdate>,
    pub(crate) cancel: CancellationToken,
}

impl Hub {
    /// Serves a Manager's stream, which replaces an earlier one of its cluster.
    pub(crate) async fn sync_manager(
        &self,
        cluster: String,
        messages: InboundStream<v1::ManagerMessage>,
    ) -> ServiceResult<ServiceStream<v1::HubUpdate>> {
        let (out, queued) = mpsc::channel(QUEUE);
        let connection = Arc::new(Connection {
            cluster: cluster.clone(),
            feed: Feed::default(),
            filled: Notify::new(),
            out,
            cancel: self.shutdown.child_token(),
        });
        // Dropped with the answer, when the Manager is gone.
        let open = connection.cancel.clone().drop_guard();
        if let Some(old) = self.managers.lock().unwrap().insert(cluster.clone(), connection.clone()) {
            old.cancel.cancel();
        }
        self.connected.notify_one();
        self.tasks.spawn(self.clone().receive(connection.clone(), messages));

        let ended = connection.cancel.clone();
        ended
            .run_until_cancelled(connection.filled.notified())
            .await
            .ok_or_else(|| ConnectError::unavailable("the stream was replaced or the cluster deleted"))?;
        tracing::info!(cluster, "manager connected");
        let changes = connection.feed.serve().map(update);
        let queued = futures::stream::unfold(queued, |mut queued| async { Some((queued.recv().await?, queued)) });
        let updates = futures::stream::select(queued, changes).take_until(ended.cancelled_owned());
        self.stream(updates.map(move |update| {
            let _ = &open;
            Ok(update)
        }))
    }

    /// Handles the messages of a Manager until its stream ends.
    async fn receive(self, connection: Arc<Connection>, mut messages: InboundStream<v1::ManagerMessage>) {
        let cluster = &connection.cluster;
        self.hold(cluster).await;
        let mut state = Mirror::default();
        while let Some(Some(message)) = connection.cancel.run_until_cancelled(messages.next()).await {
            let result = match message.map(|m| m.to_owned_message()) {
                Ok(message) => self.handle(cluster, &mut state, message).await,
                Err(e) => {
                    tracing::debug!(cluster, "manager stream: {e}");
                    break;
                }
            };
            if let Err(e) = result {
                tracing::warn!(cluster, "manager message: {e:#}");
            }
        }
        connection.cancel.cancel();
        {
            let mut managers = self.managers.lock().unwrap();
            if !managers.get(cluster).is_some_and(|current| Arc::ptr_eq(current, &connection)) {
                return;
            }
            managers.remove(cluster);
        }
        if self.release(cluster).await {
            tracing::info!(cluster, "manager disconnected");
            self.set_connected(cluster, None).await;
        }
    }

    async fn handle(&self, cluster: &str, state: &mut Mirror, message: v1::ManagerMessage) -> Result<()> {
        use manager_message::Msg;
        match message.msg {
            Some(Msg::Report(report)) => self.set_connected(cluster, Some(report.version)).await,
            Some(Msg::State(changes)) => {
                let was_synced = state.synced();
                for update in state.apply(*changes) {
                    if let Err(e) = self.apply_state(cluster, &update).await {
                        tracing::warn!(cluster, key = update.key, "manager state: {e:#}");
                    }
                }
                if !was_synced && state.synced() {
                    self.prune_cluster(cluster, state.items()).await?;
                }
            }
            Some(Msg::Event(event)) => self.store_event(cluster, *event).await?,
            Some(Msg::Flows(batch)) => {
                let mut flows = batch.flows;
                for flow in &mut flows {
                    cluster.clone_into(&mut flow.cluster);
                    self.flows.publish(flow.clone());
                }
                self.store.append_flows(flows).await?;
            }
            Some(Msg::Log(data)) => self.log_received(*data),
            None => {}
        }
        Ok(())
    }

    /// Records that a cluster's Manager of the given version is connected, or
    /// without a version that it is gone.
    async fn set_connected(&self, cluster: &str, version: Option<String>) {
        let meta = v1::Meta { name: cluster.to_owned(), ..Default::default() };
        let changed = self.change(&meta, |c: &mut v1::Cluster| {
            // It connected again in the meantime.
            if version.is_none() && self.holds(cluster) {
                return false;
            }
            let status = c.status.get_or_insert_default();
            status.connected = version.is_some();
            if let Some(version) = version.as_ref().filter(|v| !v.is_empty()) {
                status.manager_version.clone_from(version);
            }
            status.last_seen = timestamp(SystemTime::now()).into();
            true
        });
        if let Err(e) = changed.await {
            tracing::warn!(cluster, "cluster status: {e:#}");
        }
    }

    /// Whether this Hub holds the stream of the cluster's Manager.
    pub(crate) fn holds(&self, cluster: &str) -> bool {
        self.managers.lock().unwrap().contains_key(cluster)
    }

    /// Queues a message for a cluster's Manager if this Hub holds its stream. A
    /// Manager that is not connected gets the current state when it returns.
    pub(crate) fn send_to_manager(&self, cluster: &str, update: v1::HubUpdate) -> bool {
        let managers = self.managers.lock().unwrap();
        managers.get(cluster).is_some_and(|connection| connection.out.try_send(update).is_ok())
    }
}

pub(crate) fn update(msg: impl Into<hub_update::Msg>) -> v1::HubUpdate {
    v1::HubUpdate { msg: Some(msg.into()), ..Default::default() }
}
