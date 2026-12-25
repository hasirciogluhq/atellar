//! The node's data plane: routing domains, container interfaces, the eBPF maps,
//! WireGuard and the nftables table.
//!
//! Map entries are compared with what this process wrote; entries an earlier
//! agent left behind stay until a key is used again, which is harmless: kernel
//! routes and nftables are always replaced as a whole.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::Hash;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use atellar_api::{DEFAULT_DOMAIN, EnumValue, domain_id, v1};
use atellar_backbone::{Answer, Backbone, PrivateKey, Standing};
use atellar_datapath::{Datapath, Flows};
use atellar_endpoint::{Endpoints, Links, delete_netns, mac, new_netns, vrf_name};
use atellar_origin::{Route, Server, Target};
use ipnet::IpNet;
use nix::errno::Errno;
use nix::libc::{IPPROTO_TCP, IPPROTO_UDP};
use nix::net::if_::{if_indextoname, if_nametoindex};
use tokio::net::TcpListener;
use tokio::time::{Interval, MissedTickBehavior, interval, sleep};

use crate::desired::{self, Assignment, saved_assignments, veth_name};
use crate::node::addresses;
use crate::public;
use crate::watch::Watch;

const RETRY_AFTER: Duration = Duration::from_secs(5);
/// The kernel does not tell of changes of WireGuard peers.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// A peer that asked within this time is spoken for.
const ASKED_WITHIN: Duration = Duration::from_secs(2);

/// The network of a container.
pub struct Attachment {
    pub netns: PathBuf,
    /// How the node reaches the container.
    pub route: Route,
}

/// The data plane as the agent uses it; tests use a fake. Containers in the
/// host's network are never attached.
#[async_trait]
pub trait Network: Send + Sync {
    /// Creates the container's network namespace and interface, or restores them:
    /// before each start of the container, and after an agent restart while it
    /// is `running`.
    async fn attach(&self, assignment: &Assignment, running: bool) -> Result<Attachment>;
    /// Removes them by runtime ID; missing parts are fine.
    async fn detach(&self, id: &str) -> Result<()>;
    /// Moves a container from the cgroup of its last task to that of the new one
    /// (0 is none) for socket load balancing in `domain`.
    async fn cgroup(&self, old: u64, new: u64, domain: Option<u32>) -> Result<()>;
    /// Brings the node's network to `wanted`. With `repair` it does not rely on
    /// what it did before. It continues past errors and returns them all, so one
    /// bad object does not block the rest.
    async fn apply(&self, wanted: &desired::Network, repair: bool) -> Result<()>;
    /// Waits until somebody else changes the node's network; returns what.
    async fn altered(&self) -> String;
    async fn health(&self) -> Vec<v1::PeerState>;

    /// Sets what the node tells its peers about its contact with the Manager
    /// and, when `ask` is given, asks them about theirs; it tells whether the
    /// node is fenced. Returns the last answers and who asked just now.
    fn consult(&self, standing: Standing, ask: Option<bool>) -> (HashMap<String, Answer>, Vec<String>);
}

pub struct NodeNetwork {
    /// The saved relay sessions.
    relays: PathBuf,
    backbone_ip: Ipv4Addr,
    endpoints: Endpoints,
    backbone: Backbone,
    watch: Watch,
    /// Paces the look at the WireGuard peers.
    look: tokio::sync::Mutex<Interval>,
    state: tokio::sync::Mutex<State>,
    /// The containers of the node by the ifindex of their host veth.
    local: Arc<Mutex<HashMap<u32, Local>>>,
}

struct State {
    datapath: Datapath,
    /// By runtime ID.
    attached: HashMap<String, Assignment>,
    /// What somebody else changed, until it is told.
    altered: Option<String>,
    domains: HashMap<u32, Domain>,
    /// The namespaces with containers on the node, and one for the Default domain
    /// where an AccessGrant needs it.
    namespaces: HashMap<u32, v1::Namespace>,
    /// The domains with public ports on the node.
    public: HashSet<u32>,
    /// The containers that connections to public ports may lead to, by zone.
    servers: Option<HashSet<(u16, IpAddr)>>,
    routes: HashMap<(u32, IpNet), atellar_datapath::Route>,
    nodes: HashMap<Ipv4Addr, atellar_datapath::Node>,
    services: HashMap<atellar_datapath::Service, Backends>,
    /// As in their file.
    relays: Vec<v1::RelaySession>,
    /// Interfaces that decapsulate, by ifindex.
    backbone: HashMap<u32, String>,
}

struct Domain {
    zone: u16,
    /// `None` until this process has set it up.
    links: Option<Links>,
}

/// A container of the node.
struct Local {
    namespace: String,
    name: String,
    namespace_id: u32,
    addresses: [IpAddr; 2],
    route: Route,
}

/// The backends of a Service address in this cluster and in others.
#[derive(Clone, Debug, Default, PartialEq)]
struct Backends {
    local: Vec<SocketAddr>,
    remote: Vec<SocketAddr>,
}

/// What nftables translates.
#[derive(Default)]
struct Dnat {
    services: Vec<atellar_nft::Service>,
    grants: Vec<atellar_nft::Grant>,
}

/// A port of a container of the node that AccessGrants open.
#[derive(Debug, PartialEq)]
struct Exported {
    domain: u32,
    addr: SocketAddr,
    sources: Vec<IpAddr>,
}

/// Collects errors, so that work goes on.
#[derive(Default)]
struct Errors(Vec<String>);

impl Errors {
    fn note<T>(&mut self, result: Result<T>) -> Option<T> {
        result.map_err(|e| self.0.push(format!("{e:#}"))).ok()
    }

    fn result(self) -> Result<()> {
        if self.0.is_empty() { Ok(()) } else { Err(anyhow!(self.0.join("; "))) }
    }
}

impl NodeNetwork {
    /// Opens the data plane, keeping what an earlier agent set up for the
    /// containers it left running.
    pub async fn open(pin_dir: &Path, state_dir: &Path, backbone_ip: Ipv4Addr, key: &PrivateKey) -> Result<Self> {
        let backbone = Backbone::open(backbone_ip, key).await.context("backbone")?;
        // Unlike the rest, relaying stops with the agent, so it goes on at once
        // and not only when the Manager is back.
        let relays_path = state_dir.join("relays.json");
        let saved = fs::read(&relays_path).ok().and_then(|saved| serde_json::from_slice(&saved).ok());
        let relays: Vec<v1::RelaySession> = saved.unwrap_or_default();
        if let Err(e) = backbone.set_relays(&relays).await {
            tracing::warn!("saved relay sessions: {e:#}");
        }
        let mut datapath = Datapath::open(pin_dir, backbone_ip)?;
        datapath.attach_cgroup(Path::new("/sys/fs/cgroup"))?;
        let endpoints = Endpoints::open()?;
        // Domains that exist keep their zones: a new zone would recreate the VRF
        // under running containers.
        let zones = endpoints.list().await?.zones;
        let domains = zones.into_iter().filter_map(|(id, zone)| Some((id, Domain { zone: zone?, links: None })));
        let assignments = saved_assignments(state_dir);
        let public = assignments.iter().filter(|a| !a.container.spec.public_ports.is_empty());
        let state = State {
            datapath,
            attached: HashMap::new(),
            altered: None,
            domains: domains.collect(),
            public: public.filter_map(Assignment::domain).collect(),
            servers: None,
            namespaces: assignments.into_iter().map(|a| (a.namespace.namespace_id, a.namespace)).collect(),
            routes: HashMap::new(),
            nodes: HashMap::new(),
            services: HashMap::new(),
            relays,
            backbone: HashMap::new(),
        };
        let mut look = interval(LOOK_EVERY);
        look.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Ok(Self {
            relays: relays_path,
            backbone_ip,
            endpoints,
            backbone,
            watch: Watch::open()?,
            look: look.into(),
            state: state.into(),
            local: Default::default(),
        })
    }

    pub async fn flows(&self) -> Result<Flows> {
        self.state.lock().await.datapath.flows()
    }

    /// The namespace and name of the container behind a host veth.
    pub fn container(&self, ifindex: u32) -> Option<(String, String)> {
        self.local.lock().unwrap().get(&ifindex).map(|c| (c.namespace.clone(), c.name.clone()))
    }

    /// Serves the ingress tunnels to the node's containers on its backbone IP.
    pub async fn serve_origin(&self, key_pair: &atellar_pki::KeyPair, ca_pem: &str) -> Result<()> {
        let local = self.local.clone();
        let lookup = move |target: &Target| {
            let local = local.lock().unwrap();
            let is_target =
                |c: &&Local| c.namespace_id == target.namespace_id && c.addresses.contains(&target.addr.ip());
            Some(local.values().find(is_target)?.route.clone())
        };
        let server = Server::new(key_pair, ca_pem, lookup)?;
        loop {
            match TcpListener::bind((self.backbone_ip, atellar_origin::PORT)).await {
                Ok(listener) => server.serve(listener).await,
                Err(e) => tracing::warn!("origin listener: {e}"),
            };
            sleep(RETRY_AFTER).await;
        }
    }

    /// The state for a change. What somebody else changed until now is kept
    /// apart from what the caller changes.
    async fn lock(&self) -> tokio::sync::MutexGuard<'_, State> {
        let mut state = self.state.lock().await;
        if let Some(what) = self.watch.read() {
            state.altered.get_or_insert(what);
        }
        state
    }

    /// Creates or restores the interface of a container.
    async fn attach_container(&self, state: &mut State, assignment: &Assignment, running: bool) -> Result<Attachment> {
        let (id, container, ns) = (assignment.id(), &assignment.container, &assignment.namespace);
        let address = |s: &str| format!("container address {s:?}");
        let ipv4: Ipv4Addr = container.status.ipv4.parse().with_context(|| address(&container.status.ipv4))?;
        let ipv6: Ipv6Addr = container.status.ipv6.parse().with_context(|| address(&container.status.ipv6))?;
        let domain = domain_id(ns);

        state.namespaces.insert(ns.namespace_id, ns.clone());
        if state.domains.get(&domain).is_none_or(|d| d.links.is_none()) {
            state.ensure_domain(&self.endpoints, domain, false).await?;
        }
        state.set_namespace(ns)?;
        let netns = new_netns(&id).await?;
        let own_stack = running && ns.runtime_class == v1::RuntimeClass::Gvisor;
        let interface = atellar_endpoint::Container { host_name: veth_name(&id), netns, domain, ipv4, ipv6, own_stack };
        let ifindex = self.endpoints.add_container(&interface).await?;
        let endpoint = atellar_datapath::Endpoint {
            namespace_id: ns.namespace_id,
            ipv4,
            ipv6,
            mac: mac(ipv4),
            bandwidth: (container.spec.resources.bandwidth_bps / 8).max(0) as u64,
        };
        state.datapath.set_endpoint(ifindex, &endpoint)?;
        state.datapath.attach_container(ifindex)?;
        let route = Route::Domain { vrf: vrf_name(domain), zone: state.domains[&domain].zone };
        let local = Local {
            namespace: container.meta.namespace.clone(),
            name: container.meta.name.clone(),
            namespace_id: ns.namespace_id,
            addresses: [ipv4.into(), ipv6.into()],
            route: route.clone(),
        };
        // Its last interface may have been deleted by somebody.
        let mut containers = self.local.lock().unwrap();
        let old =
            containers.extract_if(|i, c| *i != ifindex && (&c.namespace, &c.name) == (&local.namespace, &local.name));
        for (old, _) in old.collect::<Vec<_>>() {
            state.datapath.delete_endpoint(old)?;
            state.datapath.detach(old)?;
        }
        containers.insert(ifindex, local);
        Ok(Attachment { netns: interface.netns, route })
    }

    /// Forgets a host veth that is about to be deleted.
    fn forget_veth(&self, state: &mut State, name: &str) -> Result<()> {
        let ifindex = match if_nametoindex(name) {
            Err(Errno::ENODEV) => return Ok(()),
            ifindex => ifindex?,
        };
        self.local.lock().unwrap().remove(&ifindex);
        state.datapath.delete_endpoint(ifindex)?;
        state.datapath.detach(ifindex)
    }

    async fn sync_domains(&self, state: &mut State, wanted: &desired::Network, repair: bool, errors: &mut Errors) {
        state.namespaces.clone_from(&wanted.namespaces);
        if !wanted.exports.is_empty() {
            // The aliases are addresses of the Default domain, under its own ID.
            let ns = || v1::Namespace { namespace_id: DEFAULT_DOMAIN, ..Default::default() };
            state.namespaces.entry(DEFAULT_DOMAIN).or_insert_with(ns);
        }
        state.public = wanted.public.values().filter_map(Assignment::domain).collect();
        for id in state.domain_ids() {
            errors.note(state.ensure_domain(&self.endpoints, id, repair).await);
        }
        for ns in state.namespaces.clone().values() {
            errors.note(state.set_namespace(ns));
        }

        let Some(inventory) = errors.note(self.endpoints.list().await) else { return };
        for name in inventory.veths.iter().filter(|name| !wanted.veths.contains(*name)) {
            errors.note(self.forget_veth(state, name));
            errors.note(self.endpoints.remove_container(name).await);
        }
        let used = state.domain_ids();
        for id in inventory.zones.into_keys().filter(|id| !used.contains(id)) {
            if let Some(links) = state.domains.get(&id).and_then(|d| d.links) {
                errors.note(state.datapath.delete_domain(links.tx));
                errors.note(state.datapath.detach(links.tx));
            }
            if errors.note(self.endpoints.remove_domain(id).await).is_some() {
                state.domains.remove(&id);
            }
        }
    }

    /// Remote prefixes: eBPF routes and the kernel routes into atl-tx.
    async fn sync_routes(&self, state: &mut State, wanted: &[v1::Route], errors: &mut Errors) {
        let mut remote: HashMap<u32, Vec<IpNet>> =
            state.domain_ids().into_iter().map(|domain| (domain, Vec::new())).collect();
        let mut routes = HashMap::new();
        for r in wanted {
            let Some(prefixes) = remote.get_mut(&r.domain_id) else { continue };
            let parsed = r.prefix.parse::<IpNet>().map_err(anyhow::Error::from);
            let parsed = parsed.and_then(|prefix| Ok((prefix, r.node_backbone_ip.parse()?)));
            let parsed = parsed.with_context(|| format!("route {} via {:?}", r.prefix, r.node_backbone_ip));
            if let Some((prefix, node)) = errors.note(parsed) {
                prefixes.push(prefix);
                let route = atellar_datapath::Route { node, namespace_id: r.namespace_id };
                routes.insert((r.domain_id, prefix), route);
            }
        }
        let State { datapath, routes: current, .. } = state;
        sync(current, routes, errors, |&(domain, prefix), route| match route {
            Some(route) => datapath.set_route(domain, prefix, *route),
            None => datapath.delete_route(domain, prefix),
        });
        for (domain, prefixes) in &remote {
            errors.note(self.endpoints.set_remote(*domain, prefixes).await);
        }
    }

    async fn sync_backbone(&self, state: &mut State, wanted: &desired::Network, repair: bool, errors: &mut Errors) {
        if repair {
            errors.note(self.backbone.repair().await);
            state.backbone.clear();
        }
        errors.note(self.backbone.set_peers(&wanted.peers).await);
        errors.note(self.backbone.set_relays(&wanted.relays).await);
        if state.relays != wanted.relays {
            let saved = serde_json::to_vec(&wanted.relays).map_err(anyhow::Error::from);
            if errors.note(saved.and_then(|saved| atellar_host::write_private(&self.relays, &saved))).is_some() {
                state.relays.clone_from(&wanted.relays);
            }
        }
        let nodes = self.backbone.nodes();
        let State { datapath, nodes: current, backbone, .. } = state;
        for ifindex in nodes.values().map(|n| n.ifindex).filter(|i| *i != 0) {
            if backbone.contains_key(&ifindex) {
                continue;
            }
            let attached = if_indextoname(ifindex).map_err(anyhow::Error::from).and_then(|name| {
                datapath.attach_backbone(ifindex)?;
                Ok(name.into_string()?)
            });
            if let Some(name) = errors.note(attached) {
                backbone.insert(ifindex, name);
            }
        }
        sync(current, nodes, errors, |&ip, node| match node {
            Some(node) => datapath.set_node(ip, *node),
            None => datapath.delete_node(ip),
        });
    }
}

impl State {
    /// The domains that the namespaces on the node use.
    fn domain_ids(&self) -> HashSet<u32> {
        self.namespaces.values().map(domain_id).collect()
    }

    /// Whether a domain leaks to the uplink: a Private domain when its namespace
    /// allows it, the shared Default domain when any of its namespaces on the
    /// node does.
    fn egress(&self, domain: u32) -> bool {
        self.namespaces.values().any(|ns| domain_id(ns) == domain && ns.internet_egress)
    }

    /// Creates or refreshes a routing domain.
    async fn ensure_domain(&mut self, endpoints: &Endpoints, id: u32, repair: bool) -> Result<()> {
        let zone = match self.domains.get(&id) {
            Some(domain) => domain.zone,
            None => {
                let used: HashSet<u16> = self.domains.values().map(|d| d.zone).collect();
                (1..=u16::MAX).find(|zone| !used.contains(zone)).context("no free conntrack zone")?
            }
        };
        let domain = atellar_endpoint::Domain { id, zone, egress: self.egress(id), public: self.public.contains(&id) };
        let links = endpoints.ensure_domain(domain).await.with_context(|| format!("domain {id}"))?;
        let domain = self.domains.entry(id).or_insert(Domain { zone, links: None });
        if repair || domain.links != Some(links) {
            self.datapath.set_domain(links.tx, id)?;
            self.datapath.attach_tx(links.tx)?;
            domain.links = Some(links);
        }
        Ok(())
    }

    fn set_namespace(&mut self, ns: &v1::Namespace) -> Result<()> {
        let domain = domain_id(ns);
        // Its error was reported.
        let Some(Domain { zone, links: Some(links) }) = self.domains.get(&domain) else { return Ok(()) };
        let entry = atellar_datapath::Namespace { tx_ifindex: links.tx, zone: *zone, stack: domain == DEFAULT_DOMAIN };
        self.datapath.set_namespace(ns.namespace_id, entry)
    }

    /// Services: the socket load balancer's maps and the DNAT fallback.
    fn sync_services(&mut self, wanted: &desired::Network, errors: &mut Errors) -> Dnat {
        let (services, dnat) = services(wanted, &self.zones());
        let datapath = &mut self.datapath;
        sync(&mut self.services, services, errors, |service, backends| match backends {
            Some(b) => datapath.set_service(service, &b.local, &b.remote),
            None => datapath.delete_service(service),
        });
        dnat
    }

    fn zones(&self) -> HashMap<u32, u16> {
        self.domains.iter().map(|(&id, domain)| (id, domain.zone)).collect()
    }

    fn sync_nftables(&mut self, Dnat { services, grants }: Dnat, wanted: &desired::Network) -> Result<()> {
        let zones = self.domains.iter().filter(|(_, d)| d.links.is_some());
        let default_zone = self.domains.get(&DEFAULT_DOMAIN).filter(|d| d.links.is_some()).map(|d| d.zone);
        let mut backbone: Vec<_> = self.backbone.values().cloned().collect();
        backbone.sort();
        atellar_nft::apply(&atellar_nft::State {
            zones: zones
                .map(|(&id, d)| atellar_nft::Zone { zone: d.zone, vrf: vrf_name(id), egress: self.egress(id) })
                .collect(),
            services,
            grants,
            public: public::ports(wanted.public.values(), &self.zones()),
            addresses: addresses().iter().map(IpNet::addr).collect(),
            default_zone,
            policy: wanted.policy.as_ref(),
            backbone,
        })
        .context("nftables")?;
        let servers = public::servers(wanted.public.values(), &self.zones());
        if self.servers.as_ref() != Some(&servers) {
            atellar_nft::end_others(&servers).context("connections to public ports")?;
            self.servers = Some(servers);
        }
        Ok(())
    }
}

#[async_trait]
impl Network for NodeNetwork {
    async fn attach(&self, assignment: &Assignment, running: bool) -> Result<Attachment> {
        let mut state = self.lock().await;
        let attachment = self.attach_container(&mut state, assignment, running).await;
        state.attached.insert(assignment.id(), assignment.clone());
        self.watch.read();
        attachment
    }

    async fn detach(&self, id: &str) -> Result<()> {
        let veth = veth_name(id);
        let mut state = self.lock().await;
        state.attached.remove(id);
        self.forget_veth(&mut state, &veth)?;
        self.endpoints.remove_container(&veth).await?;
        self.watch.read();
        delete_netns(id)
    }

    async fn cgroup(&self, old: u64, new: u64, domain: Option<u32>) -> Result<()> {
        let datapath = &mut self.state.lock().await.datapath;
        if old != 0 && old != new {
            datapath.delete_cgroup_domain(old)?;
        }
        match domain {
            Some(domain) if new != 0 => datapath.set_cgroup_domain(new, domain),
            _ => Ok(()),
        }
    }

    async fn apply(&self, wanted: &desired::Network, repair: bool) -> Result<()> {
        let state = &mut *self.lock().await;
        let mut errors = Errors::default();
        self.sync_domains(state, wanted, repair, &mut errors).await;
        if repair {
            for assignment in state.attached.clone().values() {
                errors.note(self.attach_container(state, assignment, true).await);
            }
        }
        self.sync_routes(state, &wanted.routes, &mut errors).await;
        self.sync_backbone(state, wanted, repair, &mut errors).await;
        let services = state.sync_services(wanted, &mut errors);
        errors.note(state.sync_nftables(services, wanted));
        self.watch.read();
        errors.result()
    }

    async fn altered(&self) -> String {
        loop {
            tokio::select! {
                readable = self.watch.readable() => if let Err(e) = readable {
                    tracing::error!("network notifications: {e:#}");
                    std::future::pending().await
                },
                _ = async { self.look.lock().await.tick().await } => {
                    if self.backbone.altered().await {
                        return "the WireGuard peers".into();
                    }
                }
            }
            if let Some(what) = self.lock().await.altered.take() {
                return what;
            }
        }
    }

    async fn health(&self) -> Vec<v1::PeerState> {
        self.backbone.health().await
    }

    fn consult(&self, standing: Standing, ask: Option<bool>) -> (HashMap<String, Answer>, Vec<String>) {
        self.backbone.set_standing(standing);
        if let Some(fenced) = ask {
            self.backbone.ask_peers(fenced);
        }
        let askers = Instant::now().checked_sub(ASKED_WITHIN).map(|since| self.backbone.askers(since));
        (self.backbone.answers(), askers.unwrap_or_default())
    }
}

/// Makes `current` equal to `wanted` with `set`, which deletes a key given no
/// value. What failed is tried again next time.
fn sync<K: Eq + Hash, V: PartialEq>(
    current: &mut HashMap<K, V>,
    wanted: HashMap<K, V>,
    errors: &mut Errors,
    mut set: impl FnMut(&K, Option<&V>) -> Result<()>,
) {
    let gone = |key: &K| !wanted.contains_key(key);
    current.retain(|key, _| !gone(key) || errors.note(set(key, None)).is_none());
    for (key, value) in wanted {
        if current.get(&key) != Some(&value) && errors.note(set(&key, Some(&value))).is_some() {
            current.insert(key, value);
        }
    }
}

/// The Services of the domains in `zones`. A backend that is exported here is
/// reached straight in its own domain: a connection is translated only once.
fn services(
    wanted: &desired::Network,
    zones: &HashMap<u32, u16>,
) -> (HashMap<atellar_datapath::Service, Backends>, Dnat) {
    let exported = exported(&wanted.exports);
    let (mut services, mut dnat) = (HashMap::new(), Dnat::default());
    for (&(proto, alias), target) in &exported {
        let Some(&zone) = zones.get(&target.domain) else { continue };
        dnat.grants.push(grant(proto, alias, zone, &[target]));
    }
    for entry in &wanted.services {
        let Some(&zone) = zones.get(&entry.domain_id) else { continue };
        for (service, backends) in service_addresses(entry) {
            let Backends { local, remote } = &backends;
            let here = local.iter().filter_map(|b| exported.get(&(service.proto, *b)));
            let here: Vec<_> = here.filter(|_| entry.domain_id == DEFAULT_DOMAIN).collect();
            match here.first().and_then(|target| zones.get(&target.domain)) {
                Some(&zone) => dnat.grants.push(grant(service.proto, service.addr, zone, &here)),
                None => dnat.services.push(atellar_nft::Service {
                    zone,
                    proto: service.proto,
                    addr: service.addr,
                    // Those of the same cluster unless there are none.
                    backends: if local.is_empty() { remote } else { local }.clone(),
                }),
            }
            services.insert(service, backends);
        }
    }
    (services, dnat)
}

/// Expands a Service into one entry per address family and port, with the
/// backends of the same family on the target port.
fn service_addresses(entry: &v1::ServiceEntry) -> Vec<(atellar_datapath::Service, Backends)> {
    let mut services = Vec::new();
    for ip in [&entry.ipv4, &entry.ipv6] {
        let Ok(ip) = ip.parse::<IpAddr>() else { continue };
        for p in &entry.ports {
            let target = if p.target_port == 0 { p.port } else { p.target_port };
            let mut backends = Backends::default();
            for b in &entry.backends {
                let Ok(backend) = if ip.is_ipv4() { &b.ipv4 } else { &b.ipv6 }.parse::<IpAddr>() else { continue };
                let list = if b.local { &mut backends.local } else { &mut backends.remote };
                list.push((backend, target as u16).into());
            }
            let addr = (ip, p.port as u16).into();
            let service = atellar_datapath::Service { domain_id: entry.domain_id, proto: protocol(p.protocol), addr };
            services.push((service, backends));
        }
    }
    services
}

/// The open ports by protocol and alias address.
fn exported(exports: &[v1::Export]) -> HashMap<(u8, SocketAddr), Exported> {
    let mut exported = HashMap::new();
    for export in exports {
        for (ip, alias) in [(&export.ipv4, &export.alias_ipv4), (&export.ipv6, &export.alias_ipv6)] {
            let (Ok(ip), Ok(alias)) = (ip.parse::<IpAddr>(), alias.parse::<IpAddr>()) else { continue };
            for rule in &export.rules {
                let port = rule.port as u16;
                let sources = rule.sources.iter().filter_map(|s| s.parse().ok());
                let target = Exported {
                    domain: export.domain_id,
                    addr: (ip, port).into(),
                    sources: sources.filter(|s: &IpAddr| s.is_ipv4() == ip.is_ipv4()).collect(),
                };
                exported.insert((protocol(rule.protocol), (alias, port).into()), target);
            }
        }
    }
    exported
}

/// Leads `addr` to `targets`, for those that may connect to all of them.
fn grant(proto: u8, addr: SocketAddr, zone: u16, targets: &[&Exported]) -> atellar_nft::Grant {
    let (first, rest) = targets.split_first().expect("a target");
    let everywhere = |s: &&IpAddr| rest.iter().all(|t| t.sources.contains(s));
    atellar_nft::Grant {
        sources: first.sources.iter().filter(everywhere).copied().collect(),
        service: atellar_nft::Service { zone, proto, addr, backends: targets.iter().map(|t| t.addr).collect() },
    }
}

pub fn protocol(protocol: EnumValue<v1::Protocol>) -> u8 {
    (if protocol == v1::Protocol::Udp { IPPROTO_UDP } else { IPPROTO_TCP }) as u8
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::io::{Read, Write};

    use atellar_endpoint::testing::{Node, dial_tcp, in_netns, serve_tcp};
    use nix::net::if_::if_nameindex;

    use super::*;
    use crate::tests::{assignment, container};

    #[test]
    fn services_by_family_and_port() {
        let port = |port, target_port, protocol: v1::Protocol| v1::ServicePort {
            port,
            target_port,
            protocol: protocol.into(),
            ..Default::default()
        };
        let backend = |ipv4: &str, ipv6: &str, local| v1::Backend {
            ipv4: ipv4.into(),
            ipv6: ipv6.into(),
            local,
            ..Default::default()
        };
        let entry = v1::ServiceEntry {
            domain_id: 7,
            ipv4: "10.96.0.1".into(),
            ipv6: "fd00::1".into(),
            ports: vec![port(80, 8080, v1::Protocol::Tcp), port(53, 0, v1::Protocol::Udp)],
            backends: vec![backend("10.128.0.2", "fd00::2", true), backend("10.129.0.3", "", false)],
            ..Default::default()
        };
        let list = |addrs: &[SocketAddr]| addrs.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(" ");
        let got: Vec<_> = service_addresses(&entry)
            .iter()
            .map(|(s, b)| format!("{} {} {}: {} | {}", s.domain_id, s.proto, s.addr, list(&b.local), list(&b.remote)))
            .collect();
        assert_eq!(
            got,
            [
                "7 6 10.96.0.1:80: 10.128.0.2:8080 | 10.129.0.3:8080",
                "7 17 10.96.0.1:53: 10.128.0.2:53 | 10.129.0.3:53",
                "7 6 [fd00::1]:80: [fd00::2]:8080 | ",
                "7 17 [fd00::1]:53: [fd00::2]:53 | ",
            ]
        );
        let headless = v1::ServiceEntry { ipv4: String::new(), ipv6: String::new(), ..entry };
        assert!(service_addresses(&headless).is_empty());
    }

    #[test]
    fn exports_lead_into_their_domain() {
        let export = |host: u8, domain_id, sources: &[&str]| v1::Export {
            domain_id,
            ipv4: "10.128.0.2".into(),
            ipv6: "fd00::2".into(),
            alias_ipv4: format!("10.128.9.{host}"),
            alias_ipv6: format!("fd00:9::{host}"),
            rules: vec![v1::ExportRule {
                port: 8080,
                sources: sources.iter().map(|s| (*s).to_owned()).collect(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let backend = |host: u8, local| v1::Backend { ipv4: format!("10.128.9.{host}"), local, ..Default::default() };
        let service = |domain_id, host: u8, backends| v1::ServiceEntry {
            domain_id,
            ipv4: format!("10.96.0.{host}"),
            ports: vec![v1::ServicePort { port: 80, target_port: 8080, ..Default::default() }],
            backends,
            ..Default::default()
        };
        let wanted = desired::Network {
            exports: vec![
                export(1, 7, &["10.128.0.5", "10.128.0.6", "fd00::5"]),
                export(2, 7, &["10.128.0.6"]),
                export(3, 8, &[]),
                export(4, 99, &["10.128.0.5"]),
            ],
            services: vec![
                service(DEFAULT_DOMAIN, 1, vec![backend(1, true), backend(2, true), backend(50, true)]),
                service(DEFAULT_DOMAIN, 2, vec![backend(50, true)]),
                // A Private domain that happens to use the address of an alias.
                service(7, 3, vec![backend(1, true)]),
            ],
            ..Default::default()
        };
        let (services, dnat) = services(&wanted, &HashMap::from([(DEFAULT_DOMAIN, 1), (7, 2), (8, 3)]));
        assert_eq!(services.len(), 3);
        let show = |s: &atellar_nft::Service| {
            let backends: Vec<_> = s.backends.iter().map(ToString::to_string).collect();
            format!("{} {} > {}", s.zone, s.addr, backends.join(" "))
        };
        let mut grants: Vec<_> = dnat.grants.iter().map(|g| format!("{} {:?}", show(&g.service), g.sources)).collect();
        grants.sort();
        assert_eq!(
            grants,
            [
                "2 10.128.9.1:8080 > 10.128.0.2:8080 [10.128.0.5, 10.128.0.6]",
                "2 10.128.9.2:8080 > 10.128.0.2:8080 [10.128.0.6]",
                "2 10.96.0.1:80 > 10.128.0.2:8080 10.128.0.2:8080 [10.128.0.6]",
                "2 [fd00:9::1]:8080 > [fd00::2]:8080 [fd00::5]",
                "2 [fd00:9::2]:8080 > [fd00::2]:8080 []",
                "3 10.128.9.3:8080 > 10.128.0.2:8080 []",
                "3 [fd00:9::3]:8080 > [fd00::2]:8080 []",
            ]
        );
        assert_eq!(
            dnat.services.iter().map(show).collect::<Vec<_>>(),
            ["1 10.96.0.2:80 > 10.128.9.50:8080", "2 10.96.0.3:80 > 10.128.9.1:8080"]
        );
    }

    /// A container that has an address.
    fn placed(name: &str, host: u8, namespace_id: u32, network_type: v1::NetworkType) -> Assignment {
        let mut a = assignment(container(name));
        let status = a.container.status.get_or_insert_default();
        (status.ipv4, status.ipv6) = (format!("10.128.0.{host}"), format!("fd00::{host}"));
        (a.namespace.namespace_id, a.namespace.network_type) = (namespace_id, network_type.into());
        a
    }

    fn output(command: &str) -> String {
        let args: Vec<_> = command.split(' ').collect();
        let output = std::process::Command::new(args[0]).args(&args[1..]).output().unwrap();
        String::from_utf8(output.stdout).unwrap()
    }

    /// Whatever somebody deletes is noticed at once and comes back, and the
    /// agent does not take its own changes for those of others.
    #[tokio::test]
    #[ignore = "needs root"]
    async fn repairs_what_others_delete() {
        let _node = Node::new().await;
        let pin_dir = PathBuf::from(format!("/sys/fs/bpf/atltest-{}", std::process::id()));
        let state = tempfile::tempdir().unwrap();
        let key = PrivateKey::generate();
        let network = NodeNetwork::open(&pin_dir, state.path(), "100.64.0.1".parse().unwrap(), &key).await.unwrap();
        let all = [placed("client", 5, 7, v1::NetworkType::Default), placed("server", 6, 7, v1::NetworkType::Default)];
        let peer = v1::Peer {
            node: "n2".into(),
            backbone_ip: "100.64.0.2".into(),
            public_key: PrivateKey::generate().public_key(),
            path_type: v1::PathType::WireguardDirect.into(),
            endpoint: "192.0.2.9:51820".into(),
            ..Default::default()
        };
        let remote = v1::Route {
            domain_id: DEFAULT_DOMAIN,
            prefix: "10.128.1.0/24".into(),
            node_backbone_ip: "100.64.0.2".into(),
            namespace_id: 7,
            ..Default::default()
        };
        let mut wanted = desired::Network { peers: vec![peer], routes: vec![remote], ..Default::default() };
        let mut namespaces = Vec::new();
        for a in &all {
            wanted.include(&a.id(), Some(a));
            namespaces.push(network.attach(a, false).await.unwrap().netns);
        }
        network.apply(&wanted, false).await.unwrap();
        serve_tcp(&namespaces[1], 8080).await;
        let undisturbed = async || tokio::time::timeout(3 * LOOK_EVERY, network.altered()).await.is_err();
        assert!(undisturbed().await, "its own changes");

        let look = || {
            let commands = [
                "ip -4 route show table all",
                "ip -6 route show table all",
                "ip rule",
                "ip -6 rule",
                "ip -br addr",
                "nft -s list table inet atellar",
                "wg show atl-wg allowed-ips",
                "wg show atl-wg endpoints",
            ];
            let lines = commands.iter().flat_map(|c| output(c).lines().map(plain).collect::<Vec<_>>());
            // The kernel adds these for the link-local addresses of new interfaces.
            lines.filter(|line| !line.contains("dev atl") || !line.contains(" metric 0")).collect::<BTreeSet<_>>()
        };
        let before = look();
        let veth = veth_name(&all[1].id());
        let peer = output("wg show atl-wg peers").trim().to_owned();
        for command in [
            "nft delete table inet atellar".to_owned(),
            "nft flush ruleset".into(),
            format!("ip link del {veth}"),
            format!("ip link set {veth} down"),
            format!("tc qdisc del dev {veth} clsact"),
            "ip link del atl-vrf1".into(),
            "ip link del atl-tx1".into(),
            "tc qdisc del dev atl-tx1 clsact".into(),
            "tc qdisc del dev atl-wg clsact".into(),
            "ip link del atl-wg".into(),
            "ip link del atl-bb".into(),
            "ip addr del 100.64.0.1/32 dev atl-bb".into(),
            "ip route del 100.64.0.2".into(),
            "ip route del 10.128.0.6 table 1001".into(),
            "ip route del 10.128.1.0/24 table 1001".into(),
            "ip rule del pref 1002".into(),
            format!("wg set atl-wg peer {peer} remove"),
        ] {
            let args: Vec<_> = command.split(' ').collect();
            if !std::process::Command::new(args[0]).args(&args[1..]).status().unwrap().success() {
                // TCX links need no qdisc.
                assert!(args[0] == "tc", "{command}");
                continue;
            }
            tokio::time::timeout(2 * LOOK_EVERY, network.altered()).await.expect(&command);
            network.apply(&wanted, true).await.expect(&command);
            let after = look();
            let missing: Vec<_> = before.symmetric_difference(&after).collect();
            assert!(missing.is_empty(), "{command}: {missing:#?}");
            assert!(dial_tcp(&namespaces[0], "10.128.0.6:8080").await, "{command}");
            assert!(undisturbed().await, "after the repair of {command}");
        }
        for a in &all {
            network.detach(&a.id()).await.unwrap();
        }
        fs::remove_dir_all(pin_dir).unwrap();
    }

    /// A line of output without what differs between equal interfaces: indexes
    /// and link-local addresses.
    fn plain(line: &str) -> String {
        let words = line.split_whitespace().filter(|word| !word.starts_with("fe80:"));
        words.map(|word| word.split("@if").next().unwrap()).collect::<Vec<_>>().join(" ")
    }

    /// A grant opens a Private container of the node to the containers it names,
    /// by the alias and by a Service, until it is taken back.
    #[tokio::test]
    #[ignore = "needs root"]
    async fn grants_open_a_private_container() {
        let _node = Node::new().await;
        let pin_dir = PathBuf::from(format!("/sys/fs/bpf/atltest-{}", std::process::id()));
        let state = tempfile::tempdir().unwrap();
        let key = PrivateKey::generate();
        let network = NodeNetwork::open(&pin_dir, state.path(), "100.64.0.1".parse().unwrap(), &key).await.unwrap();
        // The Private container has the address of the one that may connect.
        let all = [
            placed("friend", 5, 7, v1::NetworkType::Default),
            placed("stranger", 6, 7, v1::NetworkType::Default),
            placed("server", 5, 9, v1::NetworkType::Private),
        ];
        let mut wanted = desired::Network::default();
        let mut namespaces = Vec::new();
        for a in &all {
            wanted.include(&a.id(), Some(a));
            namespaces.push(network.attach(a, false).await.unwrap().netns);
        }
        let [friend, stranger, server] = &namespaces[..] else { unreachable!() };
        serve_tcp(server, 8080).await;
        serve_tcp(server, 8081).await;
        let udp = in_netns(server, || Ok(std::net::UdpSocket::bind("10.128.0.5:8080")?)).await.unwrap();
        udp.set_read_timeout(Some(Duration::from_secs(1))).unwrap();

        let rule = |protocol: v1::Protocol| v1::ExportRule {
            protocol: protocol.into(),
            port: 8080,
            sources: vec!["10.128.0.5".into(), "fd00::5".into()],
            ..Default::default()
        };
        let export = v1::Export {
            domain_id: 9,
            ipv4: "10.128.0.5".into(),
            ipv6: "fd00::5".into(),
            alias_ipv4: "10.128.9.1".into(),
            alias_ipv6: "fd00:9::1".into(),
            rules: vec![rule(v1::Protocol::Tcp), rule(v1::Protocol::Udp)],
            ..Default::default()
        };
        let service = v1::ServiceEntry {
            domain_id: DEFAULT_DOMAIN,
            ipv4: "10.96.0.1".into(),
            ports: vec![v1::ServicePort { port: 80, target_port: 8080, ..Default::default() }],
            backends: vec![v1::Backend { ipv4: "10.128.9.1".into(), local: true, ..Default::default() }],
            ..Default::default()
        };
        let targets = ["10.128.9.1:8080", "[fd00:9::1]:8080", "10.96.0.1:80", "10.128.9.1:8081"];
        let reaches = async |from: &Path| futures::future::join_all(targets.map(|to| dial_tcp(from, to))).await;
        // Whether a datagram that claims to be from the friend arrives.
        let arrives = async |from: &Path, text: &'static [u8]| {
            let send = || {
                let socket = std::net::UdpSocket::bind("10.128.0.5:0")?;
                Ok(socket.send_to(text, "10.128.9.1:8080").map(|_| ())?)
            };
            in_netns(from, send).await.unwrap();
            let mut buf = [0; 16];
            udp.recv(&mut buf).is_ok_and(|len| &buf[..len] == text)
        };

        let open = desired::Network { exports: vec![export], services: vec![service], ..wanted.clone() };
        network.apply(&open, false).await.unwrap();
        assert_eq!(reaches(friend).await, [true, true, true, false]);
        assert_eq!(reaches(stranger).await, [false; 4]);
        assert!(!dial_tcp(server, "10.128.0.6:8080").await && !dial_tcp(server, "10.128.9.1:8080").await);
        assert!(arrives(friend, b"friend").await);
        let add =
            ["-n", stranger.file_name().unwrap().to_str().unwrap(), "addr", "add", "10.128.0.5/32", "dev", "eth0"];
        assert!(std::process::Command::new("ip").args(add).status().unwrap().success());
        assert!(!arrives(stranger, b"stranger").await, "a stolen address opens nothing");

        network.apply(&wanted, false).await.unwrap();
        assert_eq!(reaches(friend).await, [false; 4]);
        assert!(!arrives(friend, b"late").await);
        for a in &all {
            network.detach(&a.id()).await.unwrap();
        }
        fs::remove_dir_all(pin_dir).unwrap();
    }

    /// An agent that restarts finds everything as the last one left it, and
    /// connections go on.
    #[tokio::test]
    #[ignore = "needs root"]
    async fn a_restart_cuts_nothing() {
        let mut node = Node::new().await;
        let pin_dir = PathBuf::from(format!("/sys/fs/bpf/atltest-{}", std::process::id()));
        let key = PrivateKey::generate();
        let state = tempfile::tempdir().unwrap();
        let open = || NodeNetwork::open(&pin_dir, state.path(), "100.64.0.1".parse().unwrap(), &key);
        let client = placed("client", 5, 7, v1::NetworkType::Default);
        let server = placed("server", 6, 7, v1::NetworkType::Default);
        let mut private = placed("private", 7, 9, v1::NetworkType::Private);
        let public_port = v1::PublicPort { port: 9001, target_port: 9000, ..Default::default() };
        private.namespace.public_ports = vec![v1::PublicPort { target_port: 0, ..public_port.clone() }];
        private.container.spec.get_or_insert_default().public_ports = vec![public_port];
        let all = [&client, &server, &private];
        let port = v1::ServicePort { port: 80, target_port: 8080, ..Default::default() };
        let backend = v1::Backend { ipv4: "10.128.0.6".into(), local: true, ..Default::default() };
        let service = v1::ServiceEntry {
            domain_id: DEFAULT_DOMAIN,
            ipv4: "10.96.0.1".into(),
            ports: vec![port],
            backends: vec![backend],
            ..Default::default()
        };
        let (a_ip, b_ip) = ("192.0.2.1".into(), "192.0.2.2".into());
        let relay = v1::RelaySession { port: 51900, a_ip, b_ip, ..Default::default() };
        let relaying = || std::net::UdpSocket::bind("0.0.0.0:51900").is_err();
        let mut wanted = desired::Network { services: vec![service], relays: vec![relay], ..Default::default() };
        for a in all {
            a.save(state.path()).unwrap();
            wanted.include(&a.id(), Some(a));
        }

        // A client outside of the cluster.
        let inet = node.netns("inet").await;
        let ip =
            |args: String| assert!(std::process::Command::new("ip").args(args.split(' ')).status().unwrap().success());
        ip(format!("link add up0 type veth peer name eth0 netns {}", inet.display()));
        ip("addr add 192.0.2.1/24 dev up0".into());
        ip("link set up0 up".into());
        ip("route add default via 192.0.2.2".into());
        let inside = format!("--net={}", inet.display());
        for args in ["addr add 192.0.2.2/24 dev eth0", "link set eth0 up"] {
            let mut command = std::process::Command::new("nsenter");
            assert!(command.arg(&inside).arg("ip").args(args.split(' ')).status().unwrap().success());
        }

        let network = open().await.unwrap();
        let mut namespaces = Vec::new();
        for a in all {
            namespaces.push(network.attach(a, false).await.unwrap().netns);
        }
        network.apply(&wanted, false).await.unwrap();
        let [from, to, other] = &namespaces[..] else { unreachable!() };
        serve_tcp(to, 8080).await;
        serve_tcp(other, 8080).await;
        let reachable = async || {
            let targets = ["10.128.0.6:8080", "[fd00::6]:8080", "10.96.0.1:80", "10.128.0.7:8080"];
            futures::future::join_all(targets.map(|to| dial_tcp(from, to))).await
        };
        assert_eq!(reachable().await, [true, true, true, false]);

        let mut connections = Vec::new();
        for (server, client, addr, client_ip) in
            [(to, from, "10.128.0.6:9000", "10.128.0.5"), (other, &inet, "192.0.2.1:9001", "192.0.2.2")]
        {
            let listener = in_netns(server, || Ok(std::net::TcpListener::bind("0.0.0.0:9000")?)).await.unwrap();
            let stream = in_netns(client, move || Ok(std::net::TcpStream::connect(addr)?)).await.unwrap();
            let (accepted, peer) = listener.accept().unwrap();
            assert_eq!(peer.ip().to_string(), client_ip);
            accepted.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            connections.push((stream, accepted));
        }
        let mut passes = |text: &[u8]| {
            for (stream, accepted) in &mut connections {
                let mut buf = vec![0; text.len()];
                stream.write_all(text).unwrap();
                accepted.read_exact(&mut buf).unwrap();
                assert_eq!(buf, text);
            }
        };
        passes(b"before");
        let links = || {
            let mut links: Vec<_> = if_nameindex().unwrap().iter().map(|i| (i.index(), i.name().to_owned())).collect();
            links.sort();
            links
        };
        let before = links();

        assert!(relaying());
        drop(network);
        // Its sessions are tasks, which end when the test yields.
        while relaying() {
            sleep(Duration::from_millis(10)).await;
        }
        passes(b"without an agent");
        assert_eq!(reachable().await, [true, true, true, false]);
        let network = open().await.unwrap();
        assert!(relaying());
        passes(b"opened");
        for (a, netns) in all.iter().zip(&namespaces) {
            assert_eq!(network.attach(a, false).await.unwrap().netns, *netns);
        }
        network.apply(&wanted, false).await.unwrap();
        passes(b"applied");
        assert_eq!((links(), reachable().await), (before, vec![true, true, true, false]));

        // What is not wanted any more goes, with the domain it was the last in.
        network.detach(&client.id()).await.unwrap();
        let mut wanted = desired::Network::default();
        wanted.include(&server.id(), Some(&server));
        network.apply(&wanted, false).await.unwrap();
        assert!(!relaying());
        assert!(!dial_tcp(&inet, "192.0.2.1:9001").await, "the public port of a removed container is open");
        let inventory = node.endpoints.list().await.unwrap();
        assert_eq!(inventory.veths, [veth_name(&server.id())]);
        assert_eq!(inventory.zones.into_keys().collect::<Vec<_>>(), [DEFAULT_DOMAIN]);

        for a in all {
            network.detach(&a.id()).await.unwrap();
        }
        fs::remove_dir_all(pin_dir).unwrap();
    }

    #[test]
    fn syncs_maps() {
        let mut current = HashMap::from([("same", 1), ("changed", 1), ("gone", 1), ("stuck", 1)]);
        let wanted = || HashMap::from([("same", 1), ("changed", 2), ("new", 3), ("broken", 4)]);
        let mut run = |fail: &[&str]| {
            let (mut calls, mut errors) = (Vec::new(), Errors::default());
            sync(&mut current, wanted(), &mut errors, |key, value| {
                calls.push((*key, value.copied()));
                if fail.contains(key) { Err(anyhow!("{key}")) } else { Ok(()) }
            });
            calls.sort();
            (calls, errors.0.len())
        };
        let all = vec![("broken", Some(4)), ("changed", Some(2)), ("gone", None), ("new", Some(3)), ("stuck", None)];
        assert_eq!(run(&["broken", "stuck"]), (all, 2));
        assert_eq!(run(&[]), (vec![("broken", Some(4)), ("stuck", None)], 0), "only what failed is tried again");
        assert_eq!(run(&[]), (vec![], 0));
        assert_eq!(current, wanted());
    }
}
