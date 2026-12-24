//! What one reconcile pass sees: the Hub's objects for this cluster by kind,
//! the cluster's nodes and containers, and what follows from both (pure).

use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Arc;

use atellar_api::{ResourceKind, v1};
use atellar_store::matches;

/// A namespace and a name in it.
pub type Named<'a> = (&'a str, &'a str);

pub fn named(meta: &v1::Meta) -> Named<'_> {
    (&meta.namespace, &meta.name)
}

/// An object that feeds carry on as it came from the Hub.
pub struct Carried<'a, T> {
    object: &'a T,
    pub resource: &'a Arc<v1::Resource>,
}

impl<T> Deref for Carried<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.object
    }
}

/// The Hub's objects for this cluster.
#[derive(Default)]
pub struct Hub<'a> {
    pub namespaces: HashMap<&'a str, Carried<'a, v1::Namespace>>,
    pub configs: HashMap<Named<'a>, Carried<'a, v1::Config>>,
    pub secrets: HashMap<Named<'a>, Carried<'a, v1::Secret>>,
    pub services: HashMap<Named<'a>, &'a v1::Service>,
    pub ingresses: Vec<&'a v1::Ingress>,
    pub policies: Vec<&'a v1::NetworkPolicy>,
    pub deployments: Vec<&'a v1::Deployment>,
    pub daemon_sets: Vec<&'a v1::DaemonSet>,
    pub jobs: Vec<&'a v1::Job>,
    pub cron_jobs: Vec<&'a v1::CronJob>,
    pub blocks: Vec<&'a v1::IPBlock>,
    pub segments: Vec<&'a v1::Segment>,
    pub paths: Vec<&'a v1::Path>,
    /// Of every cluster.
    pub nodes: HashMap<&'a str, &'a v1::Node>,
    /// Standalone containers placed on this cluster.
    pub containers: Vec<&'a v1::Container>,
    /// Containers of other clusters.
    pub endpoints: Vec<&'a v1::Endpoint>,
}

impl<'a> Hub<'a> {
    /// `resources` in a fixed order, which lists in feeds keep.
    pub fn new(resources: &'a [Arc<v1::Resource>]) -> Self {
        let mut hub = Self::default();
        for resource in resources {
            match &resource.kind {
                Some(ResourceKind::Namespace(object)) => {
                    hub.namespaces.insert(&object.meta.name, Carried { object, resource });
                }
                Some(ResourceKind::Config(object)) => {
                    hub.configs.insert(named(&object.meta), Carried { object, resource });
                }
                Some(ResourceKind::Secret(object)) => {
                    hub.secrets.insert(named(&object.meta), Carried { object, resource });
                }
                Some(ResourceKind::Service(o)) => drop(hub.services.insert(named(&o.meta), o)),
                Some(ResourceKind::Ingress(o)) => hub.ingresses.push(o),
                Some(ResourceKind::NetworkPolicy(o)) => hub.policies.push(o),
                Some(ResourceKind::Deployment(o)) => hub.deployments.push(o),
                Some(ResourceKind::DaemonSet(o)) => hub.daemon_sets.push(o),
                Some(ResourceKind::Job(o)) => hub.jobs.push(o),
                Some(ResourceKind::CronJob(o)) => hub.cron_jobs.push(o),
                Some(ResourceKind::IpBlock(o)) => hub.blocks.push(o),
                Some(ResourceKind::Segment(o)) => hub.segments.push(o),
                Some(ResourceKind::Path(o)) => hub.paths.push(o),
                Some(ResourceKind::Node(o)) => drop(hub.nodes.insert(&o.meta.name, o)),
                Some(ResourceKind::Container(o)) => hub.containers.push(o),
                Some(ResourceKind::Endpoint(o)) => hub.endpoints.push(o),
                _ => {}
            }
        }
        hub
    }
}

/// One pass over the cluster.
pub struct View<'a> {
    pub cluster: &'a str,
    pub hub: &'a Hub<'a>,
    pub nodes: &'a [Arc<v1::Node>],
    pub containers: &'a [Arc<v1::Container>],
    /// Backbone IPs by node, of every cluster.
    backbone: HashMap<&'a str, &'a str>,
    /// The containers that can be behind a Service, by namespace.
    ready: HashMap<&'a str, Vec<Backend<'a>>>,
}

/// A ready container.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Backend<'a> {
    pub labels: &'a buffa::Map<String, String>,
    pub node: &'a str,
    pub ipv4: &'a str,
    pub ipv6: &'a str,
    /// In this cluster.
    pub local: bool,
}

/// One container behind a route of an Ingress.
pub struct IngressBackend<'a> {
    pub ingress: Named<'a>,
    /// Which of its rules.
    pub rule: usize,
    pub node: &'a str,
    pub backend: v1::IngressBackend,
}

impl<'a> View<'a> {
    pub fn new(
        cluster: &'a str,
        hub: &'a Hub<'a>,
        nodes: &'a [Arc<v1::Node>],
        containers: &'a [Arc<v1::Container>],
    ) -> Self {
        let mut ready: HashMap<&str, Vec<_>> = HashMap::new();
        for c in containers.iter().filter(|c| c.status.ready && !c.status.ipv4.is_empty()) {
            let backend = Backend {
                labels: &c.meta.labels,
                node: &c.status.node,
                ipv4: &c.status.ipv4,
                ipv6: &c.status.ipv6,
                local: c.status.cluster == cluster,
            };
            ready.entry(&c.meta.namespace).or_default().push(backend);
        }
        for e in hub.endpoints.iter().filter(|e| e.ready) {
            let backend = Backend { labels: &e.labels, node: &e.node, ipv4: &e.ipv4, ipv6: &e.ipv6, local: false };
            ready.entry(&e.namespace).or_default().push(backend);
        }
        // A node that just joined is not in the Hub's feed yet.
        let known = nodes.iter().map(|n| &**n).chain(hub.nodes.values().copied());
        let backbone = known.map(|n| (n.meta.name.as_str(), n.status.backbone_ip.as_str())).collect();
        Self { cluster, hub, nodes, containers, backbone, ready }
    }

    /// The ready containers matching a Service's selector in its namespace, in
    /// every cluster; local ones first.
    pub fn backends(&self, service: &'a v1::Service) -> impl Iterator<Item = &Backend<'a>> {
        let ready = self.ready.get(service.meta.namespace.as_str()).into_iter().flatten();
        ready.filter(|b| matches(&service.selector, b.labels))
    }

    /// The backbone IP of a node of any cluster; empty when unknown.
    pub fn backbone_ip(&self, node: &str) -> String {
        self.backbone.get(node).copied().unwrap_or_default().to_owned()
    }

    /// The Ingresses the built-in ingress serves.
    pub fn ingresses(&self) -> impl Iterator<Item = &'a v1::Ingress> {
        self.hub.ingresses.iter().copied().filter(|i| i.is_built_in())
    }

    /// Every route of [`View::ingresses`] resolved to the ready containers of
    /// its Service.
    pub fn ingress_backends(&self) -> Vec<IngressBackend<'a>> {
        let mut out = Vec::new();
        for ingress in self.ingresses() {
            let namespace = ingress.meta.namespace.as_str();
            let Some(ns) = self.hub.namespaces.get(namespace) else { continue };
            for (rule, r) in ingress.all_rules().iter().enumerate() {
                let service = self.hub.services.get(&(namespace, r.service.as_str())).copied();
                let Some(service) = service else { continue };
                let port = service.ports.iter().rfind(|p| p.port == r.service_port && p.target_port != 0);
                let port = port.map_or(r.service_port, |p| p.target_port);
                out.extend(self.backends(service).map(|b| IngressBackend {
                    ingress: named(&ingress.meta),
                    rule,
                    node: b.node,
                    backend: v1::IngressBackend {
                        node_backbone_ip: self.backbone_ip(b.node),
                        namespace_id: ns.namespace_id,
                        ip: b.ipv4.to_owned(),
                        port,
                        local: b.local,
                        ..Default::default()
                    },
                }));
            }
        }
        out
    }
}
