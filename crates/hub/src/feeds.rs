//! What each Manager gets from the Hub: global objects, the workloads placed on
//! its cluster, its address blocks, and the nodes and running containers of
//! other clusters for cross-cluster routes and peering.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use atellar_api::v1::{self, ContainerPhase, EventType};
use atellar_api::{ResourceKind, resource};
use atellar_events::Subscription;
use atellar_store::{AnyObject, Event, Kind, ListOptions, Result, matches};
use atellar_stream::{Items, key, object_key};
use tokio::time::{Instant, sleep_until};

use crate::Hub;
use crate::crypt::Crypt;
use crate::managers::Connection;

/// The pause between two rebuilds of the feeds. The first change after a quiet
/// time is sent at once; the pause only groups the ones that follow.
const MIN_PAUSE: Duration = Duration::from_millis(50);
/// Rebuilds take at most a fifth of the time.
const PAUSE_PER_REBUILD: u32 = 4;
const RETRY_LOAD: Duration = Duration::from_secs(1);

/// Kinds that never change what a Manager needs.
const QUIET: [Kind; 8] = [
    Kind::Events,
    Kind::ApiKeys,
    Kind::JoinTokens,
    Kind::Users,
    Kind::Roles,
    Kind::RoleBindings,
    Kind::Kinds,
    Kind::Objects,
];

/// Who gets a resource.
enum Audience<'a> {
    Everyone,
    Cluster(&'a str),
    ClustersWith(&'a buffa::Map<String, String>),
    ClustersOf([&'a str; 2]),
    AllBut(&'a str),
    Nobody,
}

/// The stored objects that feeds are made of, kept current from the events of
/// the store.
#[derive(Default)]
struct Objects {
    clusters: HashMap<String, Arc<v1::Cluster>>,
    /// By their key in the feeds.
    resources: HashMap<String, Stored>,
}

struct Stored {
    id: String,
    version: i64,
    resource: Arc<v1::Resource>,
}

impl Objects {
    async fn load(hub: &Hub) -> Result<Self> {
        let mut objects = Self::default();
        for &kind in Kind::ALL.iter().filter(|k| !QUIET.contains(k)) {
            for object in hub.store.list(kind, &ListOptions::default()).await? {
                objects.put(&hub.crypt, object);
            }
        }
        Ok(objects)
    }

    /// Applies an event and returns whether it changed anything.
    fn apply(&mut self, crypt: &Crypt, event: Event) -> bool {
        let Some(object) = event.object.filter(|o| !QUIET.contains(&o.kind())) else { return false };
        let meta = object.meta();
        if event.ty != EventType::Deleted {
            return self.put(crypt, object);
        }
        if object.kind() == Kind::Clusters {
            return self.clusters.get(&meta.name).is_some_and(|c| c.meta.id == meta.id)
                && self.clusters.remove(&meta.name).is_some();
        }
        let key = object_key(object.kind().table(), meta);
        // An event from before the load may be about an earlier object with
        // the same name.
        self.resources.get(&key).is_some_and(|s| s.id == meta.id) && self.resources.remove(&key).is_some()
    }

    fn put(&mut self, crypt: &Crypt, object: AnyObject) -> bool {
        let (id, version) = (object.meta().id.clone(), object.meta().resource_version);
        let key = object_key(object.kind().table(), object.meta());
        if self.resources.get(&key).is_some_and(|s| s.version >= version) {
            return false;
        }
        macro_rules! wrap {
            ($($kind:ident),*) => {
                match object {
                    AnyObject::Clusters(cluster) => {
                        let old = self.clusters.get(&cluster.meta.name);
                        if old.is_some_and(|old| old.meta.resource_version >= version) {
                            return false;
                        }
                        let changed = old.is_none_or(|old| {
                            old.meta.labels != cluster.meta.labels || old.node_lost_seconds != cluster.node_lost_seconds
                        });
                        self.clusters.insert(cluster.meta.name.clone(), cluster);
                        return changed;
                    }
                    AnyObject::Secrets(secret) => {
                        let mut secret = Arc::unwrap_or_clone(secret);
                        crypt.open_secret(&mut secret);
                        secret.history.clear();
                        resource(secret)
                    }
                    AnyObject::Configs(config) => {
                        resource(v1::Config { history: Vec::new(), ..Arc::unwrap_or_clone(config) })
                    }
                    $(AnyObject::$kind(o) => resource(Arc::unwrap_or_clone(o)),)*
                    _ => return false,
                }
            };
        }
        let resource = wrap!(
            Namespaces,
            Nodes,
            Containers,
            Deployments,
            DaemonSets,
            Jobs,
            CronJobs,
            Services,
            Ingresses,
            NetworkPolicies,
            AccessGrants,
            IpBlocks,
            Segments,
            Paths
        );
        self.resources.insert(key, Stored { id, version, resource: Arc::new(resource) });
        true
    }

    fn node(&self, name: &str) -> Option<&v1::Node> {
        match &self.resources.get(&key(Kind::Nodes.table(), &format!("/{name}")))?.resource.kind {
            Some(ResourceKind::Node(node)) => Some(node),
            _ => None,
        }
    }

    fn cluster_of(&self, node: &str) -> &str {
        self.node(node).map_or("", |n| &n.cluster)
    }

    fn audience<'a>(&'a self, resource: &'a v1::Resource) -> Audience<'a> {
        use Audience::*;
        match &resource.kind {
            Some(ResourceKind::Deployment(o)) => Cluster(&o.status.cluster),
            Some(ResourceKind::Job(o)) => Cluster(&o.status.cluster),
            Some(ResourceKind::CronJob(o)) => Cluster(&o.status.cluster),
            Some(ResourceKind::IpBlock(o)) => Cluster(&o.cluster),
            Some(ResourceKind::Segment(o)) => Cluster(&o.cluster),
            Some(ResourceKind::DaemonSet(o)) => ClustersWith(&o.placement.cluster_selector),
            Some(ResourceKind::Path(o)) => ClustersOf([self.cluster_of(&o.node_a), self.cluster_of(&o.node_b)]),
            // A Manager makes the containers of workloads itself.
            Some(ResourceKind::Container(o)) if o.owner.is_empty() => Cluster(&o.status.cluster),
            Some(ResourceKind::Container(_)) => Nobody,
            _ => Everyone,
        }
    }

    /// The address of a running container for the clusters it does not run in.
    fn endpoint(&self, c: &v1::Container) -> Option<v1::Endpoint> {
        let status = &c.status;
        if status.ipv4.is_empty() || status.phase != ContainerPhase::Running {
            return None;
        }
        let namespace = self.resources.get(&key(Kind::Namespaces.table(), &format!("/{}", c.meta.namespace)));
        let namespace_id = match namespace.and_then(|s| s.resource.kind.as_ref()) {
            Some(ResourceKind::Namespace(namespace)) => namespace.namespace_id,
            _ => 0,
        };
        Some(v1::Endpoint {
            namespace: c.meta.namespace.clone(),
            namespace_id,
            name: c.meta.name.clone(),
            ipv4: status.ipv4.clone(),
            ipv6: status.ipv6.clone(),
            labels: c.meta.labels.clone(),
            cluster: status.cluster.clone(),
            node: status.node.clone(),
            node_backbone_ip: self.node(&status.node).map(|n| n.status.backbone_ip.clone()).unwrap_or_default(),
            ready: status.ready,
            alias_ipv4: status.alias_ipv4.clone(),
            alias_ipv6: status.alias_ipv6.clone(),
            ..Default::default()
        })
    }

    /// The feeds of the given clusters; `None` for a cluster that is gone.
    fn feeds<'a>(&self, clusters: impl IntoIterator<Item = &'a str>) -> Vec<Option<Items>> {
        let mut feeds: Vec<Option<(&Arc<v1::Cluster>, Items)>> = clusters
            .into_iter()
            .map(|name| {
                let cluster = self.clusters.get(name)?;
                let node_lost_seconds = cluster.node_lost_seconds;
                let config = v1::ClusterConfig { cluster: name.to_owned(), node_lost_seconds, ..Default::default() };
                Some((cluster, [(key("cluster_config", name), Arc::new(resource(config)))].into()))
            })
            .collect();
        let mut add = |key: &str, resource: &Arc<v1::Resource>, audience: Audience<'_>| {
            for (cluster, items) in feeds.iter_mut().flatten() {
                let name = &cluster.meta.name;
                let gets = match &audience {
                    Audience::Everyone => true,
                    Audience::Cluster(only) => name == only,
                    Audience::ClustersWith(selector) => matches(*selector, &cluster.meta.labels),
                    Audience::ClustersOf(clusters) => clusters.contains(&name.as_str()),
                    Audience::AllBut(not) => name != not,
                    Audience::Nobody => false,
                };
                if gets {
                    items.insert(key.to_owned(), resource.clone());
                }
            }
        };
        for (key, Stored { resource: r, .. }) in &self.resources {
            add(key, r, self.audience(r));
            if let Some(ResourceKind::Container(c)) = &r.kind
                && let Some(endpoint) = self.endpoint(c)
            {
                add(
                    &object_key("endpoints", &c.meta),
                    &Arc::new(resource(endpoint)),
                    Audience::AllBut(&c.status.cluster),
                );
            }
        }
        feeds.into_iter().map(|feed| feed.map(|(_, items)| items)).collect()
    }
}

impl Hub {
    /// Keeps the feeds of the connected Managers current. `events` must have
    /// started before the first Manager connected.
    pub(crate) async fn keep_feeds(self, mut events: Subscription<Event>) {
        let mut objects = Objects::default();
        // Whether the objects changed since the last rebuild, and whether they
        // must be read again: events were lost, or a Manager connected, which
        // may know more than this Hub got events for.
        let (mut changed, mut stale) = (false, false);
        let mut next = Instant::now();
        loop {
            tokio::select! {
                biased;
                event = events.recv() => match event {
                    Some(event) => changed |= objects.apply(&self.crypt, event),
                    None => {
                        events = self.store.subscribe();
                        stale = true;
                    }
                },
                () = self.connected.notified() => stale = true,
                () = sleep_until(next), if changed || stale => {
                    // Managers that connect from here on wake the next round.
                    let connections: Vec<_> = self.managers.lock().unwrap().values().cloned().collect();
                    if connections.is_empty() {
                        objects = Objects::default();
                    } else if stale {
                        match Objects::load(&self).await {
                            Ok(loaded) => objects = loaded,
                            Err(e) => {
                                tracing::warn!("read the objects for the Managers: {e:#}");
                                next = Instant::now() + RETRY_LOAD;
                                continue;
                            }
                        }
                    }
                    (changed, stale) = (false, false);
                    let start = Instant::now();
                    fill(&objects, &connections);
                    next = Instant::now() + (start.elapsed() * PAUSE_PER_REBUILD).max(MIN_PAUSE);
                }
            }
        }
    }
}

/// Makes the feeds of the connections current; a feed only sends what changed.
fn fill(objects: &Objects, connections: &[Arc<Connection>]) {
    let feeds = objects.feeds(connections.iter().map(|c| c.cluster.as_str()));
    for (connection, feed) in connections.iter().zip(feeds) {
        match feed {
            Some(items) => {
                connection.feed.sync("", items);
                connection.filled.notify_one();
            }
            // Its credentials went with the cluster.
            None => connection.cancel.cancel(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(name: &str) -> v1::Meta {
        v1::Meta { name: name.into(), id: name.into(), resource_version: 1, ..Default::default() }
    }

    fn labels(region: &str) -> buffa::Map<String, String> {
        [("region".to_owned(), region.to_owned())].into_iter().collect()
    }

    fn container(name: &str, owner: &str, cluster: &str, phase: ContainerPhase) -> AnyObject {
        let status = v1::ContainerStatus {
            cluster: cluster.into(),
            node: format!("{cluster}-1"),
            ipv4: "10.128.0.2".into(),
            phase: phase.into(),
            ..Default::default()
        };
        v1::Container {
            meta: v1::Meta { namespace: "web".into(), ..meta(name) }.into(),
            owner: owner.into(),
            status: status.into(),
            ..Default::default()
        }
        .into()
    }

    #[test]
    fn each_cluster_gets_what_it_needs() {
        let crypt = Crypt::new(&[vec![7; 32]]).unwrap();
        let mut objects = Objects::default();
        for region in ["eu", "us"] {
            let cluster =
                v1::Cluster { meta: v1::Meta { labels: labels(region), ..meta(region) }.into(), ..Default::default() };
            objects.put(&crypt, cluster.into());
            let status = v1::NodeStatus { backbone_ip: "100.64.0.9".into(), ..Default::default() }.into();
            let node = v1::Node {
                meta: meta(&format!("{region}-1")).into(),
                cluster: region.into(),
                status,
                ..Default::default()
            };
            objects.put(&crypt, node.into());
            let status = v1::DeploymentStatus { cluster: region.into(), ..Default::default() }.into();
            objects.put(&crypt, v1::Deployment { meta: meta(region).into(), status, ..Default::default() }.into());
            let placement = v1::Placement { cluster_selector: labels(region), ..Default::default() }.into();
            objects.put(&crypt, v1::DaemonSet { meta: meta(region).into(), placement, ..Default::default() }.into());
        }
        let path = |a: &str, b: &str| v1::Path {
            meta: meta(&format!("{a}--{b}")).into(),
            node_a: a.into(),
            node_b: b.into(),
            ..Default::default()
        };
        for object in [
            v1::Namespace { meta: meta("web").into(), namespace_id: 7, ..Default::default() }.into(),
            path("eu-1", "us-1").into(),
            path("eu-1", "eu-2").into(),
            container("alone", "", "eu", ContainerPhase::Running),
            container("owned", "deployment/x", "eu", ContainerPhase::Running),
            container("starting", "deployment/x", "eu", ContainerPhase::Creating),
        ] {
            assert!(objects.put(&crypt, object));
        }
        let keys = |feed: &Option<Items>| {
            let mut keys: Vec<_> = feed.as_ref().unwrap().keys().cloned().collect();
            keys.sort_unstable();
            keys
        };
        let feeds = objects.feeds(["eu", "us", "gone"]);
        assert_eq!(
            keys(&feeds[0]),
            [
                "cluster_config/eu",
                "containers/web/alone",
                "daemon_sets//eu",
                "deployments//eu",
                "namespaces//web",
                "nodes//eu-1",
                "nodes//us-1",
                "paths//eu-1--eu-2",
                "paths//eu-1--us-1",
            ]
        );
        assert_eq!(
            keys(&feeds[1]),
            [
                "cluster_config/us",
                "daemon_sets//us",
                "deployments//us",
                "endpoints/web/alone",
                "endpoints/web/owned",
                "namespaces//web",
                "nodes//eu-1",
                "nodes//us-1",
                "paths//eu-1--us-1",
            ]
        );
        assert!(feeds[2].is_none());
        let endpoint = &feeds[1].as_ref().unwrap()["endpoints/web/owned"];
        let Some(ResourceKind::Endpoint(endpoint)) = &endpoint.kind else { panic!("{endpoint:?}") };
        assert_eq!((endpoint.namespace_id, endpoint.node_backbone_ip.as_str()), (7, "100.64.0.9"));
    }

    /// Events from before a load must not undo what it read.
    #[test]
    fn old_events_change_nothing() {
        let crypt = Crypt::new(&[vec![7; 32]]).unwrap();
        let config = |id: &str, version| {
            let meta = v1::Meta { name: "a".into(), id: id.into(), resource_version: version, ..Default::default() };
            AnyObject::from(v1::Config { meta: meta.into(), ..Default::default() })
        };
        let mut objects = Objects::default();
        objects.put(&crypt, config("new", 5));
        for (ty, id, version, want) in [
            (EventType::Modified, "old", 3, false),
            (EventType::Deleted, "old", 4, false),
            (EventType::Added, "new", 5, false),
            (EventType::Modified, "new", 6, true),
            (EventType::Deleted, "new", 7, true),
        ] {
            let object = config(id, version);
            let event = Event { kind: object.kind(), ty, object: Some(object) };
            assert_eq!(objects.apply(&crypt, event), want, "{ty:?} {id} {version}");
        }
    }
}
