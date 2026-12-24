use std::collections::HashMap;
use std::sync::Arc;

use atellar_api::v1::EventType;
use tokio::sync::mpsc;

use crate::{Event, Kind, ListOptions, Result, Store};

/// Sends every matching object as `Added`, one `Synced` event, then live
/// changes. The channel ends when the store closes it or the watcher falls too
/// far behind; the caller then watches again. Dropping it ends the watch.
pub async fn watch(store: &Arc<dyn Store>, kind: Kind, opts: ListOptions) -> Result<mpsc::Receiver<Event>> {
    // Subscribe before listing so nothing written in between is lost; events
    // older than the listed version of an object are skipped below.
    let mut sub = store.subscribe();
    let objects = store.list(kind, &opts).await?;
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        let mut seen = HashMap::with_capacity(objects.len());
        for o in objects {
            seen.insert(o.meta().id.clone(), o.meta().resource_version);
            if tx.send(Event { kind, ty: EventType::Added, object: Some(o) }).await.is_err() {
                return;
            }
        }
        if tx.send(Event { kind, ty: EventType::Synced, object: None }).await.is_err() {
            return;
        }
        loop {
            let event = tokio::select! {
                e = sub.recv() => e,
                () = tx.closed() => None,
            };
            let Some(event) = event else { return };
            let Some(object) = event.object.as_ref().filter(|o| o.kind() == kind && opts.matches(o)) else { continue };
            let meta = object.meta();
            if seen.get(&meta.id).is_some_and(|rv| meta.resource_version <= *rv) {
                continue;
            }
            if event.ty == EventType::Deleted {
                seen.remove(&meta.id);
            } else {
                seen.insert(meta.id.clone(), meta.resource_version);
            }
            if tx.send(event).await.is_err() {
                return;
            }
        }
    });
    Ok(rx)
}
