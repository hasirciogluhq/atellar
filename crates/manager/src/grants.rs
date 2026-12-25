//! What AccessGrants open: Services of Private namespaces for containers of
//! Default ones (pure).
//!
//! A container behind a granted Service gets alias addresses in the Default
//! domain. Its node translates them, but only for the sources and ports of its
//! [`v1::Export`]; everybody else is still cut off.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::IpAddr;
use std::sync::Arc;

use atellar_api::resource;
use atellar_api::v1::{self, NetworkType};
use atellar_policy::Compiled;
use atellar_store::matches;
use atellar_stream::key;

use crate::view::{Backend, Hub, Named, View, named};

/// A granted Service with the containers that may connect, by open port.
pub struct Open<'a> {
    pub service: &'a v1::Service,
    ports: BTreeMap<i32, (&'a v1::ServicePort, Vec<&'a Backend<'a>>)>,
}

/// The Services that valid grants name.
fn granted<'a>(
    hub: &'a Hub<'a>,
) -> impl Iterator<Item = (&'a v1::AccessGrant, &'a v1::GrantedService, &'a v1::Service)> {
    let network = |ns: &str| hub.namespaces.get(ns).and_then(|ns| ns.network_type.as_known());
    let valid = move |g: &&v1::AccessGrant| {
        network(&g.meta.namespace) == Some(NetworkType::Private)
            && network(&g.from_namespace) == Some(NetworkType::Default)
    };
    hub.grants.iter().copied().filter(valid).flat_map(move |g| {
        let service = move |s: &'a v1::GrantedService| {
            Some((g, s, *hub.services.get(&(g.meta.namespace.as_str(), s.service.as_str()))?))
        };
        g.services.iter().filter_map(service)
    })
}

/// The granted Services by namespace.
pub struct Granted<'a>(HashMap<&'a str, Vec<&'a v1::Service>>);

impl<'a> Granted<'a> {
    pub fn new(hub: &'a Hub<'a>) -> Self {
        let mut services: HashMap<_, Vec<_>> = HashMap::new();
        for (_, _, service) in granted(hub) {
            services.entry(service.meta.namespace.as_str()).or_default().push(service);
        }
        Self(services)
    }

    /// Whether a container has yet to get alias addresses. It keeps them after
    /// its last grant is gone.
    pub fn needs_alias(&self, c: &v1::Container) -> bool {
        let services = self.0.get(c.meta.namespace.as_str()).into_iter().flatten();
        let (status, labels) = (&c.status, &c.meta.labels);
        let without = !status.ipv4.is_empty() && status.alias_ipv4.is_empty();
        without && services.into_iter().any(|s| matches(&s.selector, labels))
    }
}

pub fn open<'a>(view: &'a View<'a>) -> Vec<Open<'a>> {
    let mut services: BTreeMap<Named<'_>, Open<'_>> = BTreeMap::new();
    for (grant, granted, service) in granted(view.hub) {
        let open = services.entry(named(&service.meta)).or_insert_with(|| Open { service, ports: BTreeMap::new() });
        for port in service.ports.iter().filter(|p| granted.port == 0 || granted.port == p.port) {
            let id = port.port << 8 | port.protocol.to_i32();
            let (_, sources) = open.ports.entry(id).or_insert((port, Vec::new()));
            sources.extend(view.selected(&grant.from_namespace, &grant.from_selector));
        }
    }
    services.into_values().filter(|open| !open.ports.is_empty()).collect()
}

impl<'a> Open<'a> {
    pub fn sources(&self) -> impl Iterator<Item = &'a Backend<'a>> {
        self.ports.values().flat_map(|(_, sources)| sources).copied()
    }
}

/// The nodes of a source and a target of a grant, for every such pair.
pub fn pairs<'a>(view: &'a View<'a>) -> BTreeSet<(&'a str, &'a str)> {
    let mut pairs = BTreeSet::new();
    for open in open(view) {
        let targets: BTreeSet<_> = view.behind(open.service).map(|b| b.node).collect();
        let sources: BTreeSet<_> = open.sources().map(|s| s.node).collect();
        pairs.extend(sources.iter().flat_map(|s| targets.iter().map(|t| (*s, *t))));
    }
    pairs
}

/// The exports of every node. A grant is itself the ingress permission; the
/// egress policies of the source are applied here, so its node and the node of
/// the target need to know nothing about each other's policies.
pub fn exports<'a>(
    view: &View<'a>,
    open: &[Open<'_>],
    policies: &Compiled,
) -> HashMap<&'a str, Vec<(String, Arc<v1::Resource>)>> {
    type Rules = BTreeMap<(i32, i32), BTreeSet<String>>;
    let mut containers: BTreeMap<&str, (u32, Backend<'a>, Rules)> = BTreeMap::new();
    for open in open {
        let Some(ns) = view.hub.namespaces.get(open.service.meta.namespace.as_str()) else { continue };
        for target in view.behind(open.service).filter(|b| b.local && !b.alias_ipv4.is_empty()) {
            let entry = containers.entry(target.alias_ipv4);
            let (_, _, rules) = entry.or_insert((ns.namespace_id, *target, Rules::new()));
            for (port, sources) in open.ports.values() {
                let rule = (port.protocol.to_i32(), if port.target_port == 0 { port.port } else { port.target_port });
                let allowed = sources.iter().flat_map(|s| {
                    let pairs = [(s.ipv4, target.alias_ipv4), (s.ipv6, target.alias_ipv6)];
                    pairs.into_iter().filter(|(source, alias)| {
                        let (Ok(source), Ok(alias)) = (source.parse::<IpAddr>(), alias.parse()) else { return false };
                        policies.allows_egress(source, alias, rule)
                    })
                });
                rules.entry(rule).or_default().extend(allowed.map(|(source, _)| source.to_owned()));
            }
        }
    }
    let mut nodes: HashMap<_, Vec<_>> = HashMap::new();
    for (alias, (domain_id, target, rules)) in containers {
        let rule = |((protocol, port), sources): (_, BTreeSet<String>)| v1::ExportRule {
            protocol: i32::into(protocol),
            port,
            sources: sources.into_iter().collect(),
            ..Default::default()
        };
        let export = v1::Export {
            domain_id,
            ipv4: target.ipv4.to_owned(),
            ipv6: target.ipv6.to_owned(),
            alias_ipv4: target.alias_ipv4.to_owned(),
            alias_ipv6: target.alias_ipv6.to_owned(),
            rules: rules.into_iter().map(rule).collect(),
            ..Default::default()
        };
        nodes.entry(target.node).or_default().push((key("exports", alias), resource(export).into()));
    }
    nodes
}
