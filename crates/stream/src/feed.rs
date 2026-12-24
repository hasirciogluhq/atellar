use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;
use std::sync::{Arc, Mutex, Weak};

use atellar_api::v1;
use futures::Stream;
use tokio::sync::Notify;

/// The most changes sent in one message.
const BATCH: usize = 256;

/// The resources of a feed by key; feeds with the same resource share it.
pub type Items = HashMap<String, Arc<v1::Resource>>;

/// A keyed set of resources served to one or more subscribers.
#[derive(Clone, Default)]
pub struct Feed(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    revision: i64,
    items: BTreeMap<String, Arc<v1::Resource>>,
    subs: Vec<Weak<Subscriber>>,
}

#[derive(Default)]
struct Subscriber {
    dirty: Mutex<HashSet<String>>,
    wake: Notify,
}

impl State {
    fn put(&mut self, key: &str, r: Arc<v1::Resource>) {
        if self.items.get(key).is_some_and(|old| Arc::ptr_eq(old, &r) || *old == r) {
            return;
        }
        self.items.insert(key.to_owned(), r);
        self.mark(key);
    }

    fn delete(&mut self, key: &str) {
        if self.items.remove(key).is_some() {
            self.mark(key);
        }
    }

    fn mark(&mut self, key: &str) {
        self.revision += 1;
        self.subs.retain(|s| {
            let Some(s) = s.upgrade() else { return false };
            s.dirty.lock().unwrap().insert(key.to_owned());
            s.wake.notify_one();
            true
        });
    }
}

impl Feed {
    /// Sets a resource; an unchanged value is not sent again.
    pub fn put(&self, key: &str, r: impl Into<Arc<v1::Resource>>) {
        self.0.lock().unwrap().put(key, r.into());
    }

    pub fn delete(&self, key: &str) {
        self.0.lock().unwrap().delete(key);
    }

    /// Makes the keys starting with `prefix` exactly `items`: missing keys are
    /// deleted, others put.
    pub fn sync(&self, prefix: &str, items: Items) {
        let mut state = self.0.lock().unwrap();
        let gone: Vec<String> = state
            .items
            .range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
            .map(|(k, _)| k)
            .take_while(|k| k.starts_with(prefix))
            .filter(|k| !items.contains_key(*k))
            .cloned()
            .collect();
        for k in gone {
            state.delete(&k);
        }
        for (k, r) in items {
            state.put(&k, r);
        }
    }

    pub fn get(&self, key: &str) -> Option<Arc<v1::Resource>> {
        self.0.lock().unwrap().items.get(key).cloned()
    }

    /// The snapshot, the synced marker and then every change, forever.
    pub fn serve(&self) -> impl Stream<Item = v1::Changes> + Send + 'static + use<> {
        let sub = Arc::new(Subscriber::default());
        {
            let mut state = self.0.lock().unwrap();
            sub.dirty.lock().unwrap().extend(state.items.keys().cloned());
            state.subs.push(Arc::downgrade(&sub));
        }
        let feed = self.clone();
        futures::stream::unfold((feed, sub, Vec::new(), false), |(feed, sub, mut pending, mut synced)| async move {
            while pending.is_empty() {
                if synced {
                    sub.wake.notified().await;
                }
                pending = feed.drain(&sub);
                if !synced {
                    synced = true;
                    let revision = feed.0.lock().unwrap().revision;
                    pending.push(v1::Change { synced: true, revision, ..Default::default() });
                }
            }
            let rest = pending.split_off(pending.len().min(BATCH));
            Some((v1::Changes { changes: pending, ..Default::default() }, (feed, sub, rest, synced)))
        })
    }

    /// Turns the subscriber's dirty keys into changes with current values.
    fn drain(&self, sub: &Subscriber) -> Vec<v1::Change> {
        let state = self.0.lock().unwrap();
        let dirty = std::mem::take(&mut *sub.dirty.lock().unwrap());
        dirty
            .into_iter()
            .map(|key| v1::Change {
                revision: state.revision,
                put: state.items.get(&key).map(|r| v1::Resource::clone(r)).into(),
                key,
                ..Default::default()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use atellar_api::resource;
    use futures::{FutureExt, StreamExt};

    use super::*;
    use crate::Mirror;

    fn config(name: &str, value: &str) -> v1::Resource {
        let meta = v1::Meta { name: name.into(), ..Default::default() };
        let data = [("v".to_owned(), value.to_owned())].into_iter().collect();
        resource(v1::Config { meta: meta.into(), data, ..Default::default() })
    }

    #[tokio::test]
    async fn snapshot_then_latest_deltas() {
        let feed = Feed::default();
        feed.put("config/a", config("a", "1"));
        feed.put("config/b", config("b", "1"));
        let mut stream = pin!(feed.serve());
        let mut mirror = Mirror::default();
        assert_eq!(mirror.apply(stream.next().await.unwrap()).len(), 2);
        assert!(mirror.synced());

        feed.put("config/a", config("a", "1"));
        assert!(stream.next().now_or_never().is_none(), "an unchanged value was sent again");

        for v in ["2", "3"] {
            feed.put("config/a", config("a", v));
        }
        feed.delete("config/b");
        let mut updates = mirror.apply(stream.next().await.unwrap());
        updates.sort_by(|a, b| a.key.cmp(&b.key));
        assert_eq!(updates[0].put.as_deref(), Some(&config("a", "3")));
        assert_eq!((updates[1].key.as_str(), updates[1].put.is_none()), ("config/b", true));
    }

    #[tokio::test]
    async fn sync_replaces_a_prefix_only() {
        let feed = Feed::default();
        for k in ["peer/a", "peer/b", "peers/c"] {
            feed.put(k, config(k, "1"));
        }
        let items = [("peer/b", config("b", "2")), ("peer/d", config("d", "1"))];
        feed.sync("peer/", items.map(|(k, r)| (k.to_owned(), r.into())).into());
        let keys: Vec<String> = feed.0.lock().unwrap().items.keys().cloned().collect();
        assert_eq!(keys, ["peer/b", "peer/d", "peers/c"]);
    }

    #[tokio::test]
    async fn large_snapshots_are_batched() {
        let feed = Feed::default();
        for i in 0..BATCH + 10 {
            feed.put(&format!("config/{i}"), config("x", &i.to_string()));
        }
        let mut stream = pin!(feed.serve());
        let mut mirror = Mirror::default();
        assert_eq!(mirror.apply(stream.next().await.unwrap()).len(), BATCH);
        assert!(!mirror.synced());
        assert_eq!(mirror.apply(stream.next().await.unwrap()).len(), 10);
        assert!(mirror.synced());
    }
}
