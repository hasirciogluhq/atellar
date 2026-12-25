//! What every agent, system workload and the Hub get (pure).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::SystemTime;

use atellar_api::v1::__buffa::oneof::{env_var, mount};
use atellar_api::{DEFAULT_DOMAIN, MessageField, domain_id, resource, v1};
use atellar_auth::SYSTEM_NAMESPACE;
use atellar_policy::{Compiled, compile};
use atellar_stream::{Items, key, object_key};
use atellar_topology::Output;
use ipnet::IpNet;

use crate::controller::{owner, split_owner};
use crate::grants::{self, Open};
use crate::place::pending;
use crate::view::{Backend, View, named};

/// What workloads need to dial their Manager or the Hub.
pub struct Access {
    /// `host:port` of the Hub.
    pub hub: String,
    /// `host:port` of this replica.
    pub manager: String,
    pub ca_pem: String,
    /// Signs their tokens, and tells changed Secrets apart.
    pub cluster_key: Vec<u8>,
}

/// The resources of all feeds. What several nodes get is made once and shared.
pub struct Feeds<'a> {
    view: &'a View<'a>,
    /// The stream form of the view's containers, in the same order.
    containers: &'a [Arc<v1::Resource>],
    plan: &'a Output,
    access: &'a Access,
    now: SystemTime,
    /// The routes to every address, by routing domain.
    routes: HashMap<u32, Vec<Route<'a>>>,
    /// By routing domain.
    services: HashMap<u32, Vec<(String, Arc<v1::Resource>)>>,
    policies: Compiled,
    grants: Vec<Open<'a>>,
    /// The Private containers that grants open, by node.
    exports: HashMap<&'a str, Vec<(String, Arc<v1::Resource>)>>,
}

struct Route<'a> {
    key: String,
    /// Where the address is.
    node: &'a str,
    resource: Arc<v1::Resource>,
}

impl<'a> Feeds<'a> {
    pub fn new(
        view: &'a View<'a>,
        containers: &'a [Arc<v1::Resource>],
        plan: &'a Output,
        access: &'a Access,
        now: SystemTime,
    ) -> Self {
        let mut routes: HashMap<u32, Vec<_>> = HashMap::new();
        for (namespace, node, ip) in addresses(view) {
            let Some(ns) = view.hub.namespaces.get(namespace) else { continue };
            let Ok(prefix) = ip.parse::<IpAddr>().map(IpNet::from) else { continue };
            let domain = domain_id(ns);
            let route = v1::Route {
                domain_id: domain,
                prefix: prefix.to_string(),
                namespace_id: ns.namespace_id,
                node_backbone_ip: view.backbone_ip(node),
                ..Default::default()
            };
            let key = key("routes", &format!("{domain}/{prefix}"));
            routes.entry(domain).or_default().push(Route { key, node, resource: resource(route).into() });
        }
        let mut services: HashMap<u32, Vec<_>> = HashMap::new();
        for s in view.hub.services.values().filter(|s| s.mode == v1::ServiceMode::Vip) {
            let Some(ns) = view.hub.namespaces.get(s.meta.namespace.as_str()) else { continue };
            let backends = view.backends(s).map(|b| backend(b.ipv4, b.ipv6, b.local));
            let entry = v1::ServiceEntry {
                namespace_id: ns.namespace_id,
                domain_id: domain_id(ns),
                ipv4: s.status.ipv4.clone(),
                ipv6: s.status.ipv6.clone(),
                backends: backends.collect(),
                ..service_entry(s)
            };
            let key = object_key("service_entries", &s.meta);
            services.entry(entry.domain_id).or_default().push((key, resource(entry).into()));
        }
        // A granted Service is one of the Default domain, too, where its
        // containers have their aliases.
        let grants = grants::open(view);
        for s in grants.iter().map(|g| g.service).filter(|s| !s.status.granted_ipv4.is_empty()) {
            let backends = view.backends(s).filter(|b| !b.alias_ipv4.is_empty());
            let entry = v1::ServiceEntry {
                namespace_id: DEFAULT_DOMAIN,
                domain_id: DEFAULT_DOMAIN,
                ipv4: s.status.granted_ipv4.clone(),
                ipv6: s.status.granted_ipv6.clone(),
                backends: backends.map(|b| backend(b.alias_ipv4, b.alias_ipv6, b.local)).collect(),
                ..service_entry(s)
            };
            let key = granted_key("service_entries", &s.meta);
            services.entry(DEFAULT_DOMAIN).or_default().push((key, resource(entry).into()));
        }
        let policies = compile(
            view.hub.policies.iter().copied(),
            view.hub.namespaces.values().map(|ns| &**ns),
            &policy_endpoints(view),
        );
        let exports = grants::exports(view, &grants, &policies);
        Self { view, containers, plan, access, now, routes, services, policies, grants, exports }
    }

    /// The desired state of one node.
    pub fn agent(&self, node: &str) -> Items {
        let hub = self.view.hub;
        let mut out = Items::new();
        let config = v1::ClusterConfig {
            cluster: self.view.cluster.to_owned(),
            backbone_ip: self.view.backbone_ip(node),
            nodes: self.view.nodes.iter().map(|n| n.meta.name.clone()).collect(),
            ..Default::default()
        };
        out.insert(key("cluster_config", self.view.cluster), resource(config).into());

        let mut domains = HashSet::new();
        let placed = |c: &v1::Container| c.status.node == node && !pending(c);
        for (c, r) in self.view.containers.iter().zip(self.containers).filter(|(c, _)| placed(c)) {
            let Some(ns) = hub.namespaces.get(c.meta.namespace.as_str()) else { continue };
            out.insert(object_key("namespaces", &ns.meta), ns.resource.clone());
            if !c.spec.host_network {
                domains.insert(domain_id(ns));
            }
            out.insert(object_key("containers", &c.meta), container(c, r, self.view, self.access, self.now));
            for (kind, name) in references(&c.spec) {
                let id = (c.meta.namespace.as_str(), name);
                let object = match kind {
                    "configs" => hub.configs.get(&id).map(|o| o.resource),
                    _ => hub.secrets.get(&id).map(|o| o.resource),
                };
                out.extend(object.map(|o| (key(kind, &format!("{}/{name}", c.meta.namespace)), o.clone())));
            }
            if !c.spec.role.is_empty() {
                let secret = self.identity_secret(c);
                out.insert(object_key("secrets", &secret.meta), resource(secret).into());
            }
        }

        if let Some(exports) = self.exports.get(node) {
            domains.insert(DEFAULT_DOMAIN);
            out.extend(exports.iter().cloned());
        }

        for p in self.plan.peers.get(node).into_iter().flatten() {
            out.insert(key("peers", &p.node), resource(p.clone()).into());
        }
        for r in self.plan.relays.get(node).into_iter().flatten() {
            out.insert(key("relay_sessions", &r.port.to_string()), resource(r.clone()).into());
        }
        for domain in &domains {
            let remote = self.routes.get(domain).into_iter().flatten().filter(|r| r.node != node);
            out.extend(remote.map(|r| (r.key.clone(), r.resource.clone())));
            out.extend(self.services.get(domain).into_iter().flatten().cloned());
        }
        if domains.contains(&DEFAULT_DOMAIN) {
            out.insert(key("policy_sets", "default"), resource(self.policies.node(node)).into());
        }
        out
    }

    /// The credential of a container with a role, as the Secret that
    /// [`container`] mounts.
    fn identity_secret(&self, c: &v1::Container) -> v1::Secret {
        let namespace = &c.meta.namespace;
        let Access { cluster_key, .. } = self.access;
        let token = atellar_auth::identity_token(cluster_key, namespace, &workload(c), self.view.cluster, self.now);
        v1::Secret {
            meta: v1::Meta { namespace: namespace.clone(), name: identity_name(c), ..Default::default() }.into(),
            data: [("token".to_owned(), token.into_bytes())].into_iter().collect(),
            ..Default::default()
        }
    }

    /// What a system workload subscribed to.
    pub fn workload(&self, kinds: &[String]) -> Items {
        let hub = self.view.hub;
        let mut out = Items::new();
        for kind in kinds {
            match kind.as_str() {
                "namespaces" => {
                    out.extend(hub.namespaces.values().map(|ns| (object_key(kind, &ns.meta), ns.resource.clone())));
                }
                "dns_records" => out.extend(self.dns_records()),
                "ingress_routes" => out.extend(self.ingress_routes()),
                "certificates" => out.extend(self.certificates()),
                // Configs "acme-..." in the system namespace hold pending
                // challenges.
                "acme_challenges" => {
                    let configs = hub.configs.values().filter(|c| in_system(&c.meta, "acme-"));
                    out.extend(configs.map(|c| {
                        let text = |key| c.data.get(key).cloned().unwrap_or_default();
                        let challenge = v1::AcmeChallenge {
                            token: text("token"),
                            key_authorization: text("key_authorization"),
                            host: text("host"),
                            cert_pem: text("cert.pem"),
                            key_pem: text("key.pem"),
                            ..Default::default()
                        };
                        (object_key(kind, &c.meta), resource(challenge).into())
                    }));
                }
                _ => {}
            }
        }
        out
    }

    fn dns_records(&self) -> Items {
        let hub = self.view.hub;
        let containers = self.view.containers.iter().filter(|c| !c.status.ipv4.is_empty());
        let containers = containers.map(|c| {
            let (v4, v6) = (c.status.ipv4.clone(), c.status.ipv6.clone());
            (named(&c.meta), vec![v4], vec![v6])
        });
        let endpoints = hub
            .endpoints
            .iter()
            .map(|e| ((e.namespace.as_str(), e.name.as_str()), vec![e.ipv4.clone()], vec![e.ipv6.clone()]));
        let services = hub.services.values().map(|s| {
            let (v4, v6) = if s.mode == v1::ServiceMode::Vip {
                (vec![s.status.ipv4.clone()], vec![s.status.ipv6.clone()])
            } else {
                self.view.backends(s).map(|b| (b.ipv4.to_owned(), b.ipv6.to_owned())).unzip()
            };
            (named(&s.meta), v4, v6)
        });
        let records = containers.chain(endpoints).chain(services).filter_map(|((namespace, name), ipv4, ipv6)| {
            let record = v1::DNSRecord {
                namespace: namespace.to_owned(),
                namespace_id: hub.namespaces.get(namespace)?.namespace_id,
                name: name.to_owned(),
                ipv4,
                ipv6,
                ..Default::default()
            };
            Some((key("dns_records", &format!("{namespace}/{name}")), resource(record).into()))
        });
        records.chain(self.granted_records()).collect()
    }

    /// The names of granted Services for the containers of this cluster that
    /// may connect to them.
    fn granted_records(&self) -> impl Iterator<Item = (String, Arc<v1::Resource>)> {
        self.grants.iter().filter_map(|open| {
            let (s, status) = (open.service, &open.service.status);
            let sources = open.sources().filter(|c| c.local).flat_map(|c| [c.ipv4, c.ipv6]);
            let sources: BTreeSet<_> = sources.filter(|ip| !ip.is_empty()).collect();
            // Without sources it would be a record for everyone.
            if sources.is_empty() {
                return None;
            }
            let (ipv4, ipv6) = if status.granted_ipv4.is_empty() {
                self.view.backends(s).map(|b| (b.alias_ipv4.to_owned(), b.alias_ipv6.to_owned())).unzip()
            } else {
                (vec![status.granted_ipv4.clone()], vec![status.granted_ipv6.clone()])
            };
            let record = v1::DNSRecord {
                namespace: s.meta.namespace.clone(),
                namespace_id: self.view.hub.namespaces.get(s.meta.namespace.as_str())?.namespace_id,
                name: s.meta.name.clone(),
                ipv4,
                ipv6,
                sources: sources.into_iter().map(str::to_owned).collect(),
                ..Default::default()
            };
            Some((granted_key("dns_records", &s.meta), resource(record).into()))
        })
    }

    fn ingress_routes(&self) -> Items {
        let mut backends: HashMap<_, Vec<_>> = HashMap::new();
        for b in self.view.ingress_backends() {
            backends.entry((b.ingress, b.rule)).or_default().push(b.backend);
        }
        let mut out = Items::new();
        for i in self.view.ingresses() {
            let (namespace, name) = named(&i.meta);
            let ca = self.view.hub.configs.get(&(namespace, i.backend_ca.as_str()));
            let options = v1::Ingress { meta: MessageField::none(), status: MessageField::none(), ..i.clone() };
            for (rule, r) in i.all_rules().iter().enumerate() {
                let route = v1::IngressRoute {
                    name: format!("{namespace}/{name}"),
                    protocol: i.protocol,
                    host: i.all_hosts().first().cloned().unwrap_or_default(),
                    path: r.path.clone(),
                    port: r.port,
                    proxy_protocol: i.proxy_protocol,
                    timeout_seconds: if r.timeout_seconds == 0 { i.timeout_seconds } else { r.timeout_seconds },
                    backends: backends.remove(&((namespace, name), rule)).unwrap_or_default(),
                    ingress: options.clone().into(),
                    backend_name: format!("{}.{namespace}", r.service),
                    backend_ca_pem: ca.and_then(|c| c.data.get("ca.crt")).cloned().unwrap_or_default(),
                    ..Default::default()
                };
                out.insert(key("ingress_routes", &format!("{namespace}/{name}/{rule}")), resource(route).into());
            }
        }
        out
    }

    /// The certificates of Ingress hosts. Those from ACME are in Secrets
    /// "tls-..." of the system namespace, for hosts without their own.
    fn certificates(&self) -> Items {
        let secrets = &self.view.hub.secrets;
        let text = |s: &v1::Secret, key| s.data.get(key).map(|v| String::from_utf8_lossy(v).into_owned());
        let from_acme = secrets.values().filter(|s| in_system(&s.meta, "tls-")).map(|s| {
            let host = text(s, "host").unwrap_or_default();
            (host, text(s, "cert.pem"), text(s, "key.pem"))
        });
        let own = self.view.ingresses().filter(|i| i.terminates_tls()).flat_map(|i| {
            let secret = secrets.get(&(i.meta.namespace.as_str(), i.tls_secret.as_str()));
            let certificate = secret.map(|s| (text(s, "tls.crt"), text(s, "tls.key")));
            certificate
                .into_iter()
                .flat_map(|(cert, key)| i.all_hosts().iter().map(move |host| (host.clone(), cert.clone(), key.clone())))
        });
        // By host: an own certificate replaces the one from ACME.
        let all = from_acme.chain(own).map(|(host, cert_pem, key_pem)| {
            let key = key("certificates", &host);
            let (cert_pem, key_pem) = (cert_pem.unwrap_or_default(), key_pem.unwrap_or_default());
            (key, resource(v1::Certificate { host, cert_pem, key_pem, ..Default::default() }).into())
        });
        all.collect()
    }
}

/// The one workload that may subscribe to a kind.
pub fn subscriber(kind: &str) -> Option<&'static str> {
    match kind {
        "namespaces" | "dns_records" => Some("dns"),
        "ingress_routes" | "certificates" | "acme_challenges" => Some("ingress"),
        _ => None,
    }
}

/// The cluster's state as the Hub gets it, without the workload statuses.
pub fn up(view: &View<'_>, containers: &[Arc<v1::Resource>], plan: &Output) -> Items {
    let mut out = Items::new();
    for n in view.nodes {
        let node = v1::Node { meta: identity(&n.meta), status: n.status.clone(), ..Default::default() };
        out.insert(object_key("nodes", &n.meta), resource(node).into());
    }
    for (c, r) in view.containers.iter().zip(containers) {
        out.insert(object_key("containers", &c.meta), r.clone());
    }
    for s in &plan.segments {
        out.insert(object_key("segments", &s.meta), resource(s.clone()).into());
    }
    for p in &plan.paths {
        out.insert(object_key("paths", &p.meta), resource(p.clone()).into());
    }
    out
}

/// Only what names an object: the rest of a status update is not the Manager's.
pub fn identity<T: From<v1::Meta>>(meta: &v1::Meta) -> T {
    v1::Meta { name: meta.name.clone(), namespace: meta.namespace.clone(), ..Default::default() }.into()
}

/// What system workloads find in their environment to dial their Manager.
const ACCESS_ENV: [&str; 5] = ["ATELLAR_MANAGER", "ATELLAR_TOKEN", "ATELLAR_CA", "ATELLAR_NODE", "ATELLAR_BACKBONE_IP"];

/// What containers with a role find in their environment to dial the Hub.
const IDENTITY_ENV: [&str; 4] = ["ATELLAR_HUB", "ATELLAR_CA", "ATELLAR_NAMESPACE", "ATELLAR_TOKEN_FILE"];
/// Where their credential is; a mount follows its Secret, unlike env vars.
const IDENTITY_PATH: &str = "/var/run/atellar";

/// Who the credential of a container with a role is for.
fn workload(c: &v1::Container) -> String {
    if c.owner.is_empty() { owner("container", &c.meta.name) } else { c.owner.clone() }
}

/// The API takes no names with dots in container specs, so nobody else can use
/// this Secret.
fn identity_name(c: &v1::Container) -> String {
    format!("identity.{}", workload(c).replace('/', "."))
}

/// The system workload a container belongs to.
fn system_workload(c: &v1::Container) -> Option<&str> {
    let ("daemonset", workload) = split_owner(&c.owner) else { return None };
    (c.meta.namespace == SYSTEM_NAMESPACE && atellar_auth::workload_scopes(workload).is_some()).then_some(workload)
}

/// A container as its node gets it: one of a system workload with what it needs
/// to dial its Manager, one with a role with its credential for the Hub. What
/// is added to the spec stays the same for a whole period, so the container is
/// not recreated every time.
pub fn container(
    c: &v1::Container,
    resource: &Arc<v1::Resource>,
    view: &View<'_>,
    access: &Access,
    now: SystemTime,
) -> Arc<v1::Resource> {
    let mut added = v1::ContainerSpec::default();
    let mut set = |name: &str, value: String| {
        let source = Some(env_var::Source::Value(value));
        added.env.push(v1::EnvVar { name: name.to_owned(), source, ..Default::default() });
    };
    if let Some(workload) = system_workload(c) {
        let values = [
            access.manager.clone(),
            atellar_auth::workload_token(&access.cluster_key, workload, view.cluster, now),
            access.ca_pem.clone(),
            c.status.node.clone(),
            view.backbone_ip(&c.status.node),
        ];
        ACCESS_ENV.into_iter().zip(values).for_each(|(name, value)| set(name, value));
    } else if !c.spec.role.is_empty() {
        let token = format!("{IDENTITY_PATH}/token");
        let values = [access.hub.clone(), access.ca_pem.clone(), c.meta.namespace.clone(), token];
        IDENTITY_ENV.into_iter().zip(values).for_each(|(name, value)| set(name, value));
        let secret = v1::KeyRef { name: identity_name(c), ..Default::default() };
        let source = Some(mount::Source::Secret(secret.into()));
        added.mounts.push(v1::Mount { path: IDENTITY_PATH.to_owned(), source, read_only: true, ..Default::default() });
    } else {
        return resource.clone();
    }
    let mut c = c.clone();
    let spec = c.spec.get_or_insert_default();
    spec.env.extend(added.env);
    spec.mounts.extend(added.mounts);
    atellar_api::resource(c).into()
}

/// Undoes what [`container`] added to a container its node reports.
pub fn remove_access(c: &mut v1::Container) {
    let added = if system_workload(c).is_some() {
        &ACCESS_ENV[..]
    } else if !c.spec.role.is_empty() {
        &IDENTITY_ENV
    } else {
        return;
    };
    let spec = c.spec.get_or_insert_default();
    spec.env.retain(|e| !added.contains(&e.name.as_str()));
    spec.mounts.retain(|m| m.path != IDENTITY_PATH);
}

fn in_system(meta: &v1::Meta, prefix: &str) -> bool {
    meta.namespace == SYSTEM_NAMESPACE && meta.name.starts_with(prefix)
}

/// What a Service is in every domain.
fn service_entry(s: &v1::Service) -> v1::ServiceEntry {
    v1::ServiceEntry {
        namespace: s.meta.namespace.clone(),
        name: s.meta.name.clone(),
        mode: s.mode,
        ports: s.ports.clone(),
        ..Default::default()
    }
}

fn backend(ipv4: &str, ipv6: &str, local: bool) -> v1::Backend {
    v1::Backend { ipv4: ipv4.to_owned(), ipv6: ipv6.to_owned(), local, ..Default::default() }
}

/// The key of what a granted Service is in the Default domain.
fn granted_key(kind: &str, meta: &v1::Meta) -> String {
    format!("{}/granted", object_key(kind, meta))
}

/// Namespace, node and address of every container of every cluster. Aliases
/// belong to the system namespace, whose blocks they are from.
fn addresses<'a>(view: &View<'a>) -> impl Iterator<Item = (&'a str, &'a str, &'a str)> {
    view.reachable().flat_map(|(namespace, c)| {
        let own = [c.ipv4, c.ipv6].map(|ip| (namespace, c.node, ip));
        own.into_iter().chain([c.alias_ipv4, c.alias_ipv6].map(|ip| (SYSTEM_NAMESPACE, c.node, ip)))
    })
}

/// The containers as the Default domain sees them: Private ones by alias.
fn policy_endpoints<'a>(view: &View<'a>) -> Vec<atellar_policy::Endpoint<'a>> {
    let endpoint = |(namespace, c): (&'a str, &Backend<'a>)| {
        let private = view.hub.namespaces.get(namespace)?.network_type == v1::NetworkType::Private;
        let (ipv4, ipv6) = if private { (c.alias_ipv4, c.alias_ipv6) } else { (c.ipv4, c.ipv6) };
        let (ipv4, ipv6) = (Some(ipv4.parse().ok()?), ipv6.parse().ok());
        Some(atellar_policy::Endpoint { namespace, labels: c.labels, node: c.node, ipv4, ipv6 })
    };
    view.reachable().filter_map(endpoint).collect()
}

/// Kind and name of the Configs and Secrets a container uses.
fn references(spec: &v1::ContainerSpec) -> impl Iterator<Item = (&'static str, &str)> {
    let env = spec.env.iter().filter_map(|e| match e.source.as_ref()? {
        env_var::Source::Config(r) => Some(("configs", r.name.as_str())),
        env_var::Source::Secret(r) => Some(("secrets", r.name.as_str())),
        env_var::Source::Value(_) => None,
    });
    let mounts = spec.mounts.iter().filter_map(|m| match m.source.as_ref()? {
        mount::Source::Config(r) => Some(("configs", r.name.as_str())),
        mount::Source::Secret(r) => Some(("secrets", r.name.as_str())),
        mount::Source::HostPath(_) => None,
    });
    env.chain(mounts)
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use atellar_api::ResourceKind;
    use atellar_api::v1::{NetworkType, ServiceMode};

    use super::*;
    use crate::view::Hub;

    fn meta(namespace: &str, name: &str) -> v1::Meta {
        v1::Meta { namespace: namespace.into(), name: name.into(), ..Default::default() }
    }

    fn labels() -> buffa::Map<String, String> {
        [("app".to_owned(), "api".to_owned())].into_iter().collect()
    }

    fn container(namespace: &str, name: &str, node: &str, ipv4: &str) -> v1::Container {
        let status = v1::ContainerStatus {
            cluster: "eu".into(),
            node: node.into(),
            ipv4: ipv4.into(),
            ready: true,
            ..Default::default()
        };
        v1::Container {
            meta: v1::Meta { labels: labels(), ..meta(namespace, name) }.into(),
            status: status.into(),
            ..Default::default()
        }
    }

    fn hub() -> Vec<Arc<v1::Resource>> {
        let namespace = |name: &str, namespace_id, network_type: NetworkType| {
            let meta = meta("", name).into();
            resource(v1::Namespace { meta, namespace_id, network_type: network_type.into(), ..Default::default() })
        };
        let node = |name: &str, cluster: &str, backbone_ip: &str| {
            let status = v1::NodeStatus { backbone_ip: backbone_ip.into(), ..Default::default() };
            let meta = meta("", name).into();
            resource(v1::Node { meta, cluster: cluster.into(), status: status.into(), ..Default::default() })
        };
        let service = |name: &str, mode: ServiceMode| {
            let ports = vec![v1::ServicePort { port: 80, target_port: 8080, ..Default::default() }];
            let status = v1::ServiceStatus { ipv4: "10.96.0.1".into(), ..Default::default() };
            resource(v1::Service {
                meta: meta("web", name).into(),
                selector: labels(),
                mode: mode.into(),
                ports,
                status: status.into(),
                ..Default::default()
            })
        };
        let secret = |namespace: &str, name: &str| {
            let data = [("host", "a.example"), ("cert.pem", "cert"), ("key.pem", "key")];
            let data = data.into_iter().map(|(k, v)| (k.to_owned(), v.as_bytes().to_vec())).collect();
            resource(v1::Secret { meta: meta(namespace, name).into(), data, ..Default::default() })
        };
        let config = |namespace: &str, name: &str| {
            let data = [("token".to_owned(), "tok".to_owned())].into_iter().collect();
            resource(v1::Config { meta: meta(namespace, name).into(), data, ..Default::default() })
        };
        let ingress = v1::Ingress {
            meta: meta("web", "site").into(),
            host: "a.example".into(),
            service: "vip".into(),
            service_port: 80,
            ..Default::default()
        };
        let remote = v1::Endpoint {
            namespace: "web".into(),
            name: "api-9".into(),
            node: "us-1".into(),
            labels: labels(),
            ipv4: "10.1.9.1".into(),
            ready: true,
            ..Default::default()
        };
        let resources = [
            namespace("web", 2, NetworkType::Default),
            namespace("vault", 3, NetworkType::Private),
            namespace(SYSTEM_NAMESPACE, 1, NetworkType::Default),
            node("n1", "eu", "100.64.0.1"),
            node("n2", "eu", "100.64.0.2"),
            node("us-1", "us", "100.64.0.9"),
            service("vip", ServiceMode::Vip),
            service("headless", ServiceMode::Dns),
            secret("web", "password"),
            secret("web", "unused"),
            secret(SYSTEM_NAMESPACE, "tls-a.example"),
            config("web", "settings"),
            config(SYSTEM_NAMESPACE, "acme-tok"),
            resource(ingress),
            resource(remote),
        ];
        resources.into_iter().map(Arc::new).collect()
    }

    fn access() -> Access {
        Access { hub: "h:7443".into(), manager: "m:7441".into(), ca_pem: "ca".into(), cluster_key: b"key".to_vec() }
    }

    /// Runs `check` with the feeds of a cluster of two nodes.
    fn with_feeds(check: impl FnOnce(&Feeds<'_>)) {
        let resources = hub();
        let hub = Hub::new(&resources);
        let mut api = container("web", "api-1", "n1", "10.1.0.1");
        let reference = |name: &str| v1::KeyRef { name: name.into(), ..Default::default() };
        api.spec.get_or_insert_default().env = [
            env_var::Source::Config(reference("missing").into()),
            env_var::Source::Secret(reference("password").into()),
        ]
        .map(|source| v1::EnvVar { source: Some(source), ..Default::default() })
        .to_vec();
        let mount = mount::Source::Config(reference("settings").into());
        api.spec.get_or_insert_default().mounts = vec![v1::Mount { source: Some(mount), ..Default::default() }];
        let dns = v1::Container {
            owner: "daemonset/dns".into(),
            spec: v1::ContainerSpec { host_network: true, ..Default::default() }.into(),
            ..container(SYSTEM_NAMESPACE, "dns-1", "n2", "")
        };
        let containers =
            [api, container("web", "api-2", "n2", "10.1.0.2"), container("vault", "db", "n2", "10.9.0.1"), dns]
                .map(Arc::new);
        let forms = containers.each_ref().map(|c| Arc::new(resource(v1::Container::clone(c))));
        let view = View::new("eu", &hub, &[], &containers);
        let plan = Output {
            peers: [("n1".to_owned(), vec![v1::Peer { node: "n2".into(), ..Default::default() }])].into(),
            ..Default::default()
        };
        check(&Feeds::new(&view, &forms, &plan, &access(), UNIX_EPOCH));
    }

    fn keys(items: &Items) -> Vec<&str> {
        let mut keys: Vec<_> = items.keys().map(String::as_str).collect();
        keys.sort_unstable();
        keys
    }

    #[test]
    fn a_node_gets_what_its_containers_need() {
        with_feeds(|feeds| {
            let n1 = feeds.agent("n1");
            let want = [
                "cluster_config/eu",
                "configs/web/settings",
                "containers/web/api-1",
                "namespaces//web",
                "peers/n2",
                "policy_sets/default",
                "routes/1/10.1.0.2/32",
                "routes/1/10.1.9.1/32",
                "secrets/web/password",
                "service_entries/web/vip",
            ];
            assert_eq!(keys(&n1), want);
            let Some(ResourceKind::Route(route)) = &n1["routes/1/10.1.9.1/32"].kind else { panic!() };
            assert_eq!((route.node_backbone_ip.as_str(), route.namespace_id), ("100.64.0.9", 2));
            let Some(ResourceKind::ServiceEntry(entry)) = &n1["service_entries/web/vip"].kind else { panic!() };
            let backends: Vec<_> = entry.backends.iter().map(|b| (b.ipv4.as_str(), b.local)).collect();
            assert_eq!(backends, [("10.1.0.1", true), ("10.1.0.2", true), ("10.1.9.1", false)]);

            // No route leads from one routing domain to another.
            let n2 = feeds.agent("n2");
            assert!(n2.contains_key("containers/vault/db"));
            assert!(!keys(&n2).iter().any(|k| k.starts_with("routes/") && k.contains("10.9.")), "{:?}", keys(&n2));
            assert_eq!(keys(&feeds.agent("empty")), ["cluster_config/eu"]);
        });
    }

    #[test]
    fn a_grant_leads_into_a_private_namespace() {
        let ports = vec![v1::ServicePort { port: 5432, target_port: 15432, ..Default::default() }];
        let status = v1::ServiceStatus {
            ipv4: "10.97.0.1".into(),
            granted_ipv4: "10.96.0.9".into(),
            granted_ipv6: "fd96::9".into(),
            ..Default::default()
        };
        let db = v1::Service {
            meta: meta("vault", "db").into(),
            selector: labels(),
            mode: ServiceMode::Vip.into(),
            ports,
            status: status.into(),
            ..Default::default()
        };
        let grant = |from: &str, port| v1::AccessGrant {
            meta: meta("vault", "edge").into(),
            from_namespace: from.into(),
            services: vec![v1::GrantedService { service: "db".into(), port, ..Default::default() }],
            ..Default::default()
        };
        let egress = |peers| v1::NetworkPolicy {
            meta: meta("web", "out").into(),
            restrict_egress: true,
            egress: vec![v1::PolicyRule { peers, ..Default::default() }],
            ..Default::default()
        };
        let peer = |cidr: &str| vec![v1::PolicyPeer { cidr: cidr.into(), ..Default::default() }];
        let mut target = container("vault", "db-1", "n2", "10.1.0.1");
        let aliases = target.status.get_or_insert_default();
        (aliases.alias_ipv4, aliases.alias_ipv6) = ("10.3.0.1".into(), "fd03::1".into());
        let containers = [container("web", "api-1", "n1", "10.1.0.1"), target].map(Arc::new);
        let forms = containers.each_ref().map(|c| Arc::new(resource(v1::Container::clone(c))));
        let feeds = |extra: Vec<v1::Resource>| {
            let resources: Vec<_> = hub().into_iter().chain(extra.into_iter().map(Arc::new)).collect();
            let hub = Hub::new(&resources);
            let view = View::new("eu", &hub, &[], &containers);
            let (plan, access) = (Output::default(), access());
            let feeds = Feeds::new(&view, &forms, &plan, &access, UNIX_EPOCH);
            (feeds.agent("n1"), feeds.agent("n2"), feeds.workload(&["dns_records".to_owned()]))
        };
        let sources = |n2: &Items| match &n2["exports/10.3.0.1"].kind {
            Some(ResourceKind::Export(e)) => {
                assert_eq!((e.domain_id, e.ipv4.as_str(), e.alias_ipv6.as_str()), (3, "10.1.0.1", "fd03::1"));
                assert_eq!((e.rules.len(), e.rules[0].port), (1, 15432));
                e.rules[0].sources.clone()
            }
            other => panic!("{other:?}"),
        };

        let (n1, n2, dns) = feeds(vec![resource(db.clone()), resource(grant("web", 0))]);
        let Some(ResourceKind::ServiceEntry(entry)) = &n1["service_entries/vault/db/granted"].kind else { panic!() };
        assert_eq!((entry.domain_id, entry.ipv4.as_str(), entry.ipv6.as_str()), (1, "10.96.0.9", "fd96::9"));
        let backends: Vec<_> = entry.backends.iter().map(|b| (b.ipv4.as_str(), b.ipv6.as_str(), b.local)).collect();
        assert_eq!(backends, [("10.3.0.1", "fd03::1", true)]);
        let Some(ResourceKind::Route(route)) = &n1["routes/1/10.3.0.1/32"].kind else { panic!() };
        assert_eq!((route.node_backbone_ip.as_str(), route.namespace_id), ("100.64.0.2", 1));
        assert!(!n1.contains_key("exports/10.3.0.1"));
        // Its node needs the way back, also into another cluster.
        assert!(n2.contains_key("routes/1/10.1.0.1/32") && n2.contains_key("routes/1/10.1.9.1/32"), "{:?}", keys(&n2));
        assert_eq!(sources(&n2), ["10.1.0.1", "10.1.9.1"]);
        let Some(ResourceKind::DnsRecord(record)) = &dns["dns_records/vault/db/granted"].kind else { panic!() };
        assert_eq!(
            (record.namespace_id, &record.ipv4[..], &record.sources[..]),
            (3, &["10.96.0.9".to_owned()][..], &["10.1.0.1".to_owned()][..])
        );

        for (name, extra, want) in [
            ("egress elsewhere", vec![grant("web", 0).into(), egress(peer("192.0.2.0/24")).into()], Some(0)),
            ("egress to the alias", vec![grant("web", 0).into(), egress(peer("10.3.0.1/32")).into()], Some(2)),
            ("no grant", vec![], None),
            ("another port", vec![grant("web", 80).into()], None),
            ("a Private source", vec![grant("vault", 0).into()], None),
        ] {
            let extra: Vec<atellar_api::ResourceKind> = extra;
            let extra = extra.into_iter().map(|kind| v1::Resource { kind: Some(kind), ..Default::default() });
            let (n1, n2, dns) = feeds(extra.chain([resource(db.clone())]).collect());
            let got = n2.keys().any(|k| k.starts_with("exports/")).then(|| sources(&n2).len());
            assert_eq!(got, want, "{name}");
            if want.is_none() {
                assert!(!n1.keys().chain(dns.keys()).any(|k| k.ends_with("/granted")), "{name}");
            }
        }
    }

    #[test]
    fn system_workloads_get_access_to_the_manager() {
        with_feeds(|feeds| {
            let n2 = feeds.agent("n2");
            let key = format!("containers/{SYSTEM_NAMESPACE}/dns-1");
            let Some(ResourceKind::Container(dns)) = &n2[&key].kind else { panic!() };
            let names: Vec<_> = dns.spec.env.iter().map(|e| e.name.as_str()).collect();
            assert_eq!(names, ACCESS_ENV);
            let Some(env_var::Source::Value(token)) = &dns.spec.env[1].source else { panic!() };
            let claims = atellar_auth::verify(b"key", token, UNIX_EPOCH).unwrap();
            assert_eq!((claims.name.as_str(), claims.cluster.as_str()), ("dns", "eu"));
            assert_eq!(dns.spec.env[4].source, Some(env_var::Source::Value("100.64.0.2".into())));

            let mut adopted = v1::Container::clone(dns);
            remove_access(&mut adopted);
            assert!(adopted.spec.env.is_empty());
        });
    }

    #[test]
    fn containers_with_a_role_get_a_credential() {
        let resources = hub();
        let hub = Hub::new(&resources);
        let mut op = v1::Container { owner: "deployment/op".into(), ..container("web", "op-1", "n1", "10.1.0.1") };
        op.spec.get_or_insert_default().role = "operator".into();
        let containers = [Arc::new(op.clone())];
        let forms = [Arc::new(resource(op.clone()))];
        let view = View::new("eu", &hub, &[], &containers);
        let (plan, access) = (Output::default(), access());
        let at = |now| Feeds::new(&view, &forms, &plan, &access, now).agent("n1");
        let items = at(UNIX_EPOCH);
        let Some(ResourceKind::Container(got)) = &items["containers/web/op-1"].kind else { panic!() };
        assert_eq!(got.spec.env.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), IDENTITY_ENV);
        let Some(mount::Source::Secret(mounted)) = &got.spec.mounts[0].source else { panic!() };
        let token = |items: &Items| {
            let secret = &items[&format!("secrets/web/{}", mounted.name)];
            let Some(ResourceKind::Secret(secret)) = &secret.kind else { panic!() };
            String::from_utf8(secret.data["token"].clone()).unwrap()
        };
        assert_eq!(atellar_auth::verify(b"key", &token(&items), UNIX_EPOCH).unwrap().name, "web/deployment/op");

        // A new token changes the Secret alone.
        let later = at(UNIX_EPOCH + std::time::Duration::from_secs(3600));
        assert_ne!(token(&later), token(&items));
        assert_eq!(later["containers/web/op-1"], items["containers/web/op-1"]);

        let mut adopted = v1::Container::clone(got);
        remove_access(&mut adopted);
        assert_eq!(adopted, op);
    }

    #[test]
    fn workloads_get_the_kinds_they_ask_for() {
        with_feeds(|feeds| {
            let get = |kind: &str| feeds.workload(&[kind.to_owned()]);
            let dns = get("dns_records");
            let records = ["vault/db", "web/api-1", "web/api-2", "web/api-9", "web/headless", "web/vip"]
                .map(|r| format!("dns_records/{r}"));
            assert_eq!(keys(&dns), records);
            let ipv4 = |name: &str| match &dns[&format!("dns_records/web/{name}")].kind {
                Some(ResourceKind::DnsRecord(r)) => r.ipv4.clone(),
                other => panic!("{other:?}"),
            };
            assert_eq!(ipv4("vip"), ["10.96.0.1"]);
            assert_eq!(ipv4("headless"), ["10.1.0.1", "10.1.0.2", "10.1.9.1"]);

            let routes = get("ingress_routes");
            let Some(ResourceKind::IngressRoute(route)) = &routes["ingress_routes/web/site/0"].kind else { panic!() };
            let backends: Vec<_> =
                route.backends.iter().map(|b| (b.ip.as_str(), b.port, &*b.node_backbone_ip)).collect();
            let want = [("10.1.0.1", "100.64.0.1"), ("10.1.0.2", "100.64.0.2"), ("10.1.9.1", "100.64.0.9")];
            assert_eq!(backends, want.map(|(ip, node)| (ip, 8080, node)));

            let certificates = get("certificates");
            assert_eq!(keys(&certificates), ["certificates/a.example"]);
            let Some(ResourceKind::Certificate(c)) = &certificates["certificates/a.example"].kind else { panic!() };
            assert_eq!((&*c.host, &*c.cert_pem, &*c.key_pem), ("a.example", "cert", "key"));
            let challenges = get("acme_challenges");
            assert_eq!(keys(&challenges), [format!("acme_challenges/{SYSTEM_NAMESPACE}/acme-tok")]);
            assert_eq!(get("namespaces").len(), 3);
            assert!(get("secrets").is_empty());
        });
    }

    #[test]
    fn an_ingress_gets_a_route_per_rule_and_its_own_certificate() {
        let config = v1::Config {
            meta: meta("web", "backend-ca").into(),
            data: [("ca.crt".to_owned(), "ca pem".to_owned())].into_iter().collect(),
            ..Default::default()
        };
        let secret = v1::Secret {
            meta: meta("web", "own").into(),
            data: [("tls.crt", "own cert"), ("tls.key", "own key")]
                .map(|(k, v)| (k.to_owned(), v.as_bytes().to_vec()))
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let rule = |path: &str, service: &str, timeout_seconds| v1::IngressRule {
            path: path.into(),
            service: service.into(),
            service_port: 80,
            timeout_seconds,
            ..Default::default()
        };
        let shop = v1::Ingress {
            meta: meta("web", "shop").into(),
            hosts: vec!["a.example".into(), "*.b.example".into()],
            rules: vec![rule("/api", "vip", 9), rule("/", "gone", 0)],
            timeout_seconds: 5,
            tls_secret: "own".into(),
            backend_ca: "backend-ca".into(),
            sticky: true,
            status: v1::IngressStatus { message: "not for the ingress".into(), ..Default::default() }.into(),
            ..Default::default()
        };
        // Another controller serves this one.
        let foreign = v1::Ingress {
            meta: meta("web", "foreign").into(),
            hosts: vec!["c.example".into()],
            class: "other".into(),
            ..shop.clone()
        };
        let mut resources = hub();
        resources.extend([resource(config), resource(secret), resource(shop), resource(foreign)].map(Arc::new));
        let hub = Hub::new(&resources);
        let containers = [Arc::new(container("web", "api-1", "n1", "10.1.0.1"))];
        let view = View::new("eu", &hub, &[], &containers);
        let (plan, access) = (Output::default(), access());
        let feeds = Feeds::new(&view, &[], &plan, &access, UNIX_EPOCH);

        let routes = feeds.workload(&["ingress_routes".to_owned()]);
        assert_eq!(
            keys(&routes),
            ["ingress_routes/web/shop/0", "ingress_routes/web/shop/1", "ingress_routes/web/site/0"]
        );
        let route = |key: &str| match &routes[key].kind {
            Some(ResourceKind::IngressRoute(r)) => r.clone(),
            other => panic!("{other:?}"),
        };
        let (api, rest) = (route("ingress_routes/web/shop/0"), route("ingress_routes/web/shop/1"));
        assert_eq!((&*api.path, api.timeout_seconds, api.backends.len()), ("/api", 9, 2));
        assert_eq!((&*rest.path, rest.timeout_seconds, rest.backends.len()), ("/", 5, 0));
        assert_eq!((&*api.name, &*api.backend_name, &*api.backend_ca_pem), ("web/shop", "vip.web", "ca pem"));
        assert_eq!((&*api.host, api.ingress.hosts.len(), api.ingress.sticky), ("a.example", 2, true));
        assert!(!api.ingress.meta.is_set() && !api.ingress.status.is_set());

        let certificates = feeds.workload(&["certificates".to_owned()]);
        assert_eq!(keys(&certificates), ["certificates/*.b.example", "certificates/a.example"]);
        for certificate in certificates.values() {
            let Some(ResourceKind::Certificate(c)) = &certificate.kind else { panic!() };
            assert_eq!((&*c.cert_pem, &*c.key_pem), ("own cert", "own key"), "{}", c.host);
        }
    }
}
