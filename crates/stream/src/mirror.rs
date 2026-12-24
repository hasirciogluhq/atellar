use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use atellar_api::v1;

/// The child's copy of a [`Feed`](crate::Feed).
pub struct Mirror {
    items: HashMap<String, Arc<v1::Resource>>,
    /// The keys of a snapshot in progress; `None` once synced.
    seen: Option<HashSet<String>>,
}

/// One applied change; `put` is `None` for deletes.
#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub key: String,
    pub old: Option<Arc<v1::Resource>>,
    pub put: Option<Arc<v1::Resource>>,
}

impl Default for Mirror {
    fn default() -> Self {
        Self { items: HashMap::new(), seen: Some(HashSet::new()) }
    }
}

impl Mirror {
    /// Starts a new snapshot after reconnecting: keys the new snapshot does
    /// not contain are deleted when it completes.
    pub fn reset(&mut self) {
        self.seen = Some(HashSet::new());
    }

    /// Applies changes and returns what actually changed.
    pub fn apply(&mut self, changes: v1::Changes) -> Vec<Update> {
        let mut out = Vec::new();
        for c in changes.changes {
            if c.synced {
                if let Some(seen) = self.seen.take() {
                    let gone = self.items.extract_if(|k, _| !seen.contains(k));
                    out.extend(gone.map(|(key, old)| Update { key, old: Some(old), put: None }));
                }
                continue;
            }
            if let Some(seen) = &mut self.seen {
                seen.insert(c.key.clone());
            }
            match c.put.into_option() {
                None => {
                    if let Some(old) = self.items.remove(&c.key) {
                        out.push(Update { key: c.key, old: Some(old), put: None });
                    }
                }
                Some(put) if self.items.get(&c.key).is_some_and(|old| **old == put) => {}
                Some(put) => {
                    let put = Arc::new(put);
                    let old = self.items.insert(c.key.clone(), put.clone());
                    out.push(Update { key: c.key, old, put: Some(put) });
                }
            }
        }
        out
    }

    /// Whether the current snapshot is complete.
    pub fn synced(&self) -> bool {
        self.seen.is_none()
    }

    pub fn items(&self) -> &HashMap<String, Arc<v1::Resource>> {
        &self.items
    }
}

#[cfg(test)]
mod tests {
    use atellar_api::resource;

    use super::*;

    fn put(key: &str, name: &str) -> v1::Change {
        let meta = v1::Meta { name: name.into(), ..Default::default() };
        let r = resource(v1::Config { meta: meta.into(), ..Default::default() });
        v1::Change { key: key.into(), put: r.into(), ..Default::default() }
    }

    fn changes(changes: Vec<v1::Change>) -> v1::Changes {
        v1::Changes { changes, ..Default::default() }
    }

    #[test]
    fn a_new_snapshot_deletes_what_it_does_not_contain() {
        let synced = || v1::Change { synced: true, ..Default::default() };
        let mut m = Mirror::default();
        assert_eq!(m.apply(changes(vec![put("a", "1"), put("b", "1"), synced()])).len(), 2);
        m.reset();
        assert!(!m.synced());
        assert!(m.apply(changes(vec![put("a", "1")])).is_empty());
        assert_eq!(m.items().len(), 2, "old items stay until the snapshot completes");
        let updates = m.apply(changes(vec![synced()]));
        assert_eq!(updates.len(), 1);
        assert_eq!((updates[0].key.as_str(), &updates[0].put), ("b", &None));
    }
}
