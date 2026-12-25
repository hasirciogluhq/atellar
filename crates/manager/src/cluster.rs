//! The cluster as the store has it. Only the leader writes, so it keeps a copy
//! in memory that its own writes keep current: reads, unchanged reports and
//! reconcile passes do not touch the database.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use atellar_api::v1;
use atellar_ipam::COOLDOWN;
use atellar_store::{AnyObject, Error, Kind, ListOptions, Object, Result, Store};
use tokio::sync::{Notify, RwLock, RwLockReadGuard};
use tokio::time::Instant;

const KINDS: [Kind; 3] = [Kind::Nodes, Kind::Containers, Kind::Jobs];

/// How long a deleted container that comes back with its node is not adopted.
const DELETED_TTL: Duration = Duration::from_secs(24 * 3600);
/// The copy is made anew after this time, for a last write of the previous
/// leader that came after the first load.
const RELOAD_AFTER: Duration = Duration::from_secs(60);
/// Prefix of the keys marking deleted containers.
const DELETED: &str = "evicted/";
/// Prefix of the keys holding until when a freed address cools down.
const COOLING: &str = "cool/";

pub struct Cluster {
    store: Arc<dyn Store>,
    cache: Mutex<Cache>,
    /// Shared by writers and held alone by [`Cluster::load`], so a load misses
    /// no write.
    loading: RwLock<()>,
    /// Notified on every change.
    changed: Arc<Notify>,
}

/// A write in progress. One that is dropped before it ends, because the stream
/// it was made for broke, may or may not have reached the store.
struct Writing<'a> {
    cluster: &'a Cluster,
    ended: bool,
    _loading: RwLockReadGuard<'a, ()>,
}

#[derive(Default)]
struct Cache {
    /// By kind, namespace and name.
    objects: BTreeMap<(Kind, String, String), AnyObject>,
    /// IDs of objects deleted since the last load: a write of one that ends
    /// after the delete must not bring it back.
    deleted: HashSet<String>,
    /// The copy may differ from the store.
    stale: bool,
    loaded: Option<Instant>,
    changes: Changes,
}

/// What changed since the last [`Cluster::changes`].
#[derive(Debug, Default)]
pub struct Changes {
    /// Something other nodes or workloads may need to know.
    pub wide: bool,
    /// Namespace and name of containers whose change concerns only their own
    /// node and the Hub.
    pub containers: HashSet<(String, String)>,
}

impl Cache {
    fn put(&mut self, new: AnyObject) {
        let meta = new.meta();
        let key = (new.kind(), meta.namespace.clone(), meta.name.clone());
        let old = self.objects.get(&key);
        if self.deleted.contains(&meta.id)
            || old.is_some_and(|old| old.meta().resource_version >= meta.resource_version)
        {
            return;
        }
        match change(old, &new) {
            Change::None => {}
            Change::Container => drop(self.changes.containers.insert((key.1.clone(), key.2.clone()))),
            Change::Wide => self.changes.wide = true,
        }
        self.objects.insert(key, new);
    }

    fn remove(&mut self, old: &AnyObject) {
        let meta = old.meta();
        let key = (old.kind(), meta.namespace.clone(), meta.name.clone());
        self.deleted.insert(meta.id.clone());
        if self.objects.get(&key).is_some_and(|o| o.meta().id == meta.id) {
            self.objects.remove(&key);
            self.changes.wide = true;
        }
    }
}

#[derive(Debug, PartialEq)]
enum Change {
    None,
    Container,
    Wide,
}

fn change(old: Option<&AnyObject>, new: &AnyObject) -> Change {
    match (old, new) {
        (Some(AnyObject::Containers(old)), AnyObject::Containers(new)) => {
            let seen_by_others = |s: &v1::ContainerStatus| {
                let addresses = [&s.node, &s.ipv4, &s.ipv6, &s.alias_ipv4, &s.alias_ipv6].map(String::clone);
                (addresses, s.ready, s.public_addresses.clone())
            };
            if seen_by_others(&old.status) == seen_by_others(&new.status)
                && old.spec == new.spec
                && old.meta.labels == new.meta.labels
            {
                Change::Container
            } else {
                Change::Wide
            }
        }
        (Some(AnyObject::Nodes(old)), AnyObject::Nodes(new)) => {
            let mut beat = v1::Node::clone(old);
            beat.meta = new.meta.clone();
            beat.meta.get_or_insert_default().labels = old.meta.labels.clone();
            beat.status.get_or_insert_default().last_heartbeat = new.status.last_heartbeat.clone();
            if beat == **new { Change::None } else { Change::Wide }
        }
        _ => Change::Wide,
    }
}

impl Cluster {
    pub fn new(store: Arc<dyn Store>, changed: Arc<Notify>) -> Self {
        Self { store, cache: Mutex::default(), loading: RwLock::default(), changed }
    }

    fn cache(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap()
    }

    /// Replaces the copy with what the store has.
    pub async fn load(&self) -> Result<()> {
        let _alone = self.loading.write().await;
        let mut objects = BTreeMap::new();
        for kind in KINDS {
            for o in self.store.list(kind, &ListOptions::default()).await? {
                objects.insert((kind, o.meta().namespace.clone(), o.meta().name.clone()), o);
            }
        }
        let mut cache = self.cache();
        // Keeps the copies that are current: feeds compare them by address.
        for (key, new) in &mut objects {
            if let Some(old) = cache.objects.remove(key)
                && old.meta().resource_version == new.meta().resource_version
            {
                *new = old;
            }
        }
        cache.objects = objects;
        cache.deleted.clear();
        cache.stale = false;
        cache.loaded = Some(Instant::now());
        cache.changes.wide = true;
        Ok(())
    }

    /// Loads again if the copy is old, or a write failed or met something the
    /// copy does not have.
    pub async fn refresh(&self) -> Result<()> {
        let stale = {
            let cache = self.cache();
            cache.stale || cache.loaded.is_none_or(|t| t.elapsed() > RELOAD_AFTER)
        };
        if stale { self.load().await } else { Ok(()) }
    }

    /// The changes since the last call.
    pub fn changes(&self) -> Changes {
        std::mem::take(&mut self.cache().changes)
    }

    pub fn get<T: Object>(&self, namespace: &str, name: &str) -> Option<Arc<T>> {
        let object = self.cache().objects.get(&(T::KIND, namespace.to_owned(), name.to_owned())).cloned();
        object.and_then(T::from_any)
    }

    /// Every object of a kind, ordered by namespace and name.
    pub fn list<T: Object>(&self) -> Vec<Arc<T>> {
        let cache = self.cache();
        let objects = cache.objects.range((T::KIND, String::new(), String::new())..);
        objects.take_while(|((kind, ..), _)| *kind == T::KIND).filter_map(|(_, o)| T::from_any(o.clone())).collect()
    }

    /// Whether the store has a node; also on a standby, which has no copy.
    pub async fn knows_node(&self, name: &str) -> Result<bool> {
        match self.store.get(Kind::Nodes, "", name).await {
            Ok(_) => Ok(true),
            Err(Error::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn writing(&self) -> Writing<'_> {
        Writing { cluster: self, ended: false, _loading: self.loading.read().await }
    }

    /// Creates an object; false if there is one with its name.
    pub async fn create<T: Object>(&self, object: T) -> Result<bool> {
        let writing = self.writing().await;
        writing.wrote(self.store.create(object.into(), "").await)
    }

    /// Replaces an object; false if it changed meanwhile or is gone.
    pub async fn update<T: Object>(&self, object: T) -> Result<bool> {
        let writing = self.writing().await;
        writing.wrote(self.store.update(object.into()).await)
    }

    /// Changes an object with `f`, again when it changed meanwhile, unless `f`
    /// returns false. False if there is no such object.
    pub async fn mutate<T: Object>(
        &self,
        namespace: &str,
        name: &str,
        mut f: impl FnMut(&mut T) -> bool,
    ) -> Result<bool> {
        let mut old = self.get::<T>(namespace, name);
        loop {
            let Some(mut new) = old.as_deref().cloned() else { return Ok(false) };
            if !f(&mut new) || self.update(new).await? {
                return Ok(true);
            }
            old = match self.store.get(T::KIND, namespace, name).await {
                Ok(o) => T::from_any(o),
                Err(Error::NotFound) => None,
                Err(e) => return Err(e),
            };
        }
    }

    pub async fn delete<T: Object>(&self, namespace: &str, name: &str) -> Result<()> {
        let writing = self.writing().await;
        writing.deleted(self.store.delete(T::KIND, namespace, name).await)
    }

    /// Deletes a container. It is not adopted when its node still reports it,
    /// and its addresses cool down before they are used again, also after a
    /// restart.
    pub async fn delete_container(&self, namespace: &str, name: &str) -> Result<()> {
        let writing = self.writing().await;
        self.store.set_key(&format!("{DELETED}{namespace}/{name}"), &[1], Some(DELETED_TTL)).await?;
        let deleted = self.store.delete(Kind::Containers, namespace, name).await;
        if let Ok(AnyObject::Containers(c)) = &deleted {
            let until = (SystemTime::now() + COOLDOWN).duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
            for addr in addresses(c).chain(aliases(c)) {
                self.store.set_key(&format!("{COOLING}{addr}"), &until.to_be_bytes(), Some(COOLDOWN)).await?;
            }
        }
        // Only now: until here the copy keeps the addresses in use.
        writing.deleted(deleted)
    }

    /// Whether a container was deleted lately.
    pub async fn was_deleted(&self, namespace: &str, name: &str) -> Result<bool> {
        let key = format!("{DELETED}{namespace}/{name}");
        Ok(self.store.list_keys(&key).await?.contains_key(&key))
    }

    /// The freed addresses and until when they cool down.
    pub async fn cooling(&self) -> Result<HashMap<IpAddr, SystemTime>> {
        let keys = self.store.list_keys(COOLING).await?;
        let cooling = keys.iter().filter_map(|(key, until)| {
            let until = u64::from_be_bytes(until.as_slice().try_into().ok()?);
            Some((key.strip_prefix(COOLING)?.parse().ok()?, UNIX_EPOCH + Duration::from_secs(until)))
        });
        Ok(cooling.collect())
    }
}

impl Writing<'_> {
    fn wrote(mut self, result: Result<AnyObject>) -> Result<bool> {
        match result {
            Ok(o) => {
                self.cluster.cache().put(o);
                self.ended = true;
                Ok(true)
            }
            Err(Error::NotFound | Error::Exists | Error::Conflict) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn deleted(mut self, result: Result<AnyObject>) -> Result<()> {
        match result {
            Ok(o) => {
                self.cluster.cache().remove(&o);
                self.ended = true;
                Ok(())
            }
            Err(Error::NotFound) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

impl Drop for Writing<'_> {
    /// A write that failed met something the copy does not have.
    fn drop(&mut self) {
        if !self.ended {
            self.cluster.cache().stale = true;
        }
        self.cluster.changed.notify_one();
    }
}

/// The addresses a container has.
pub fn addresses(c: &v1::Container) -> impl Iterator<Item = IpAddr> {
    [&c.status.ipv4, &c.status.ipv6].into_iter().filter_map(|a| a.parse().ok())
}

/// The addresses in the Default domain that lead to a Private container.
pub fn aliases(c: &v1::Container) -> impl Iterator<Item = IpAddr> {
    [&c.status.alias_ipv4, &c.status.alias_ipv6].into_iter().filter_map(|a| a.parse().ok())
}

#[cfg(test)]
mod tests {
    use atellar_store::Memory;

    use super::*;

    fn container(name: &str) -> v1::Container {
        v1::Container {
            meta: v1::Meta { name: name.into(), namespace: "web".into(), ..Default::default() }.into(),
            status: v1::ContainerStatus { node: "n1".into(), ipv4: "10.128.0.1".into(), ..Default::default() }.into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn keeps_its_copy_current() {
        let store: Arc<dyn Store> = Arc::new(Memory::default());
        let cluster = Cluster::new(store.clone(), Arc::default());
        assert!(cluster.create(container("a")).await.unwrap());
        assert!(!cluster.create(container("a")).await.unwrap());
        cluster.refresh().await.unwrap();
        assert!(cluster.changes().wide);

        // A status only this node cares about, then one others see.
        let set = async |f: fn(&mut v1::ContainerStatus)| {
            let changed = |c: &mut v1::Container| {
                f(c.status.get_or_insert_default());
                true
            };
            assert!(cluster.mutate("web", "a", changed).await.unwrap());
            cluster.changes()
        };
        let changes = set(|s| s.restarts += 1).await;
        assert_eq!((changes.wide, changes.containers.len()), (false, 1));
        assert!(set(|s| s.ready = true).await.wide);
        assert!(set(|s| s.alias_ipv4 = "10.128.0.2".into()).await.wide);

        // Another writer: the change is made on top of its version.
        let mut other = v1::Container::clone(&cluster.get("web", "a").unwrap());
        other.revision = "r2".into();
        store.update(other.into()).await.unwrap();
        set(|s| s.restarts += 1).await;
        let got = cluster.get::<v1::Container>("web", "a").unwrap();
        assert_eq!((got.revision.as_str(), got.status.restarts), ("r2", 2));

        store.delete(Kind::Containers, "web", "a").await.unwrap();
        assert!(!cluster.mutate::<v1::Container>("web", "a", |_| true).await.unwrap());
        cluster.refresh().await.unwrap();
        assert!(cluster.list::<v1::Container>().is_empty());
    }

    #[tokio::test]
    async fn deleted_containers() {
        let cluster = Cluster::new(Arc::new(Memory::default()), Arc::default());
        let mut granted = container("a");
        granted.status.get_or_insert_default().alias_ipv4 = "10.128.0.2".into();
        cluster.create(granted).await.unwrap();
        let late = cluster.get::<v1::Container>("web", "a").unwrap();
        cluster.delete_container("web", "a").await.unwrap();
        cluster.delete_container("web", "a").await.unwrap();
        assert!(cluster.was_deleted("web", "a").await.unwrap());
        assert!(!cluster.was_deleted("web", "a-longer-name").await.unwrap());
        assert!(!cluster.was_deleted("web", "").await.unwrap());
        let cooling = cluster.cooling().await.unwrap();
        for address in ["10.128.0.1", "10.128.0.2"] {
            assert!(cooling[&address.parse::<IpAddr>().unwrap()] > SystemTime::now());
        }
        // A write that ends after the delete.
        cluster.cache().put(AnyObject::Containers(late));
        assert!(cluster.list::<v1::Container>().is_empty());
    }

    #[test]
    fn heartbeats_change_nothing() {
        let node = |seconds, state: v1::NodeState| {
            let status = v1::NodeStatus {
                state: state.into(),
                last_heartbeat: atellar_api::Timestamp { seconds, ..Default::default() }.into(),
                ..Default::default()
            };
            AnyObject::from(v1::Node { status: status.into(), ..Default::default() })
        };
        let old = node(1, v1::NodeState::Ready);
        assert_eq!(change(Some(&old), &node(2, v1::NodeState::Ready)), Change::None);
        assert_eq!(change(Some(&old), &node(2, v1::NodeState::Lost)), Change::Wide);
        assert_eq!(change(None, &old), Change::Wide);
    }
}
