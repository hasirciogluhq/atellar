//! The stream to the Hub. Losing it pauses only what needs the Hub; the
//! cluster keeps running on the last known state.

use std::pin::pin;
use std::time::Duration;

use anyhow::Result;
use atellar_api::v1;
use futures::{FutureExt, StreamExt};
use tokio::sync::mpsc;
use tokio::time::{interval, timeout};
use v1::__buffa::oneof::{hub_update, manager_message};

use crate::manager::Manager;

const REPORT_EVERY: Duration = Duration::from_secs(10);
const ALLOCATE_TIMEOUT: Duration = Duration::from_secs(5);

/// Keeps a stream to the Hub open.
pub async fn follow(manager: &Manager) -> ! {
    let run = |_| async {
        let ended = sync(manager, &mut *manager.hub_messages.lock().await).await;
        manager.live().hub_connected = false;
        ended
    };
    atellar_stream::follow(vec![manager.hub_address.clone()], run).await
}

pub fn message(msg: impl Into<manager_message::Msg>) -> v1::ManagerMessage {
    v1::ManagerMessage { msg: Some(msg.into()), ..Default::default() }
}

async fn sync(manager: &Manager, queued: &mut mpsc::Receiver<v1::ManagerMessage>) -> Result<()> {
    let (mut send, mut receive) = manager.hub.sync().await?.into_split();
    manager.live().hub.reset();
    let write = async {
        let version = concat!("v", env!("CARGO_PKG_VERSION")).to_owned();
        let report = message(v1::ClusterReport { version, ..Default::default() });
        let mut tick = interval(REPORT_EVERY);
        let state = async {
            manager.up_ready.wait().await;
            manager.up.serve()
        };
        let mut state = pin!(state.flatten_stream());
        loop {
            let next = tokio::select! {
                // The report comes first.
                biased;
                _ = tick.tick() => report.clone(),
                Some(changes) = state.next() => message(changes),
                Some(next) = queued.recv() => next,
            };
            if send.send(next).await.is_err() {
                // The reader learns why the stream broke.
                return std::future::pending::<()>().await;
            }
        }
    };
    let read = async {
        while let Some(update) = receive.message().await? {
            handle(manager, update.to_owned_message()).await;
        }
        Ok(())
    };
    tokio::select! {
        ended = read => ended,
        () = write => unreachable!("the writer never ends"),
    }
}

async fn handle(manager: &Manager, update: v1::HubUpdate) {
    use hub_update::Msg;
    match update.msg {
        Some(Msg::Changes(changes)) => {
            let mut live = manager.live();
            live.hub_connected = true;
            let changed = !live.hub.apply(*changes).is_empty();
            let first = live.hub.synced() && !live.hub_synced;
            if first {
                live.hub_synced = true;
                tracing::info!("hub state synced");
            }
            live.hub_changed |= changed || first;
            drop(live);
            manager.wake.notify_one();
        }
        Some(Msg::Log(request)) => manager.route_log(*request),
        // A user deleted a container of a workload; its controller replaces it.
        Some(Msg::DeleteContainer(c)) => {
            if let Err(e) = manager.cluster.delete_container(&c.namespace, &c.name).await {
                tracing::warn!(namespace = c.namespace, name = c.name, "delete container: {e:#}");
            }
        }
        None => {}
    }
}

/// Asks the Hub for another address block; fails at once while there is no
/// stream to it.
pub async fn allocate_block(manager: &Manager, namespace_id: u32, family: i32) -> Result<v1::IPBlock, String> {
    let request = v1::AllocateBlockRequest { namespace_id, family, ..Default::default() };
    let error = if !manager.live().hub_connected {
        "the Hub is not connected".to_owned()
    } else {
        match timeout(ALLOCATE_TIMEOUT, manager.hub.allocate_block(request)).await {
            Ok(Ok(block)) => return Ok(block.into_owned()),
            Ok(Err(e)) => e.to_string(),
            Err(e) => e.to_string(),
        }
    };
    Err(format!("allocate address block: {error}"))
}
