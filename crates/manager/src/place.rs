//! Gives pending containers a node and addresses.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::SystemTime;

use atellar_api::v1::{self, ContainerPhase, NodeState};
use atellar_auth::SYSTEM_NAMESPACE;
use atellar_ipam::{Allocator, Error};
use atellar_scheduler::{NoNode, Node, Request, Taken, pick};
use ipnet::IpNet;

use crate::cluster::{addresses, aliases};
use crate::controller::finished;
use crate::paths::{INGRESS_LABEL, labeled};
use crate::view::Hub;

/// Whether a container still has no node or not all its addresses.
pub fn pending(c: &v1::Container) -> bool {
    c.status.node.is_empty() || (!c.spec.host_network && c.status.ipv4.is_empty())
}

/// The nodes of the cluster with what is free on them.
pub struct Nodes<'a> {
    hub: &'a Hub<'a>,
    /// The first `schedulable` ones take new containers.
    nodes: Vec<Node<'a>>,
    schedulable: usize,
    index: HashMap<&'a str, usize>,
    /// Containers per node, by namespace and owner.
    siblings: HashMap<(String, String), HashMap<String, usize>>,
}

impl<'a> Nodes<'a> {
    pub fn new<'c>(
        hub: &'a Hub<'a>,
        nodes: &'a [Arc<v1::Node>],
        containers: impl IntoIterator<Item = &'c v1::Container>,
    ) -> Self {
        let (mut ordered, others): (Vec<_>, Vec<_>) =
            nodes.iter().partition(|n| n.status.state == NodeState::Ready && !n.unschedulable);
        let schedulable = ordered.len();
        ordered.extend(others);
        let node = |n: &'a Arc<v1::Node>| Node {
            name: &n.meta.name,
            labels: &n.meta.labels,
            free_cpu_millis: n.status.capacity.cpu_millis,
            free_memory_bytes: n.status.capacity.memory_bytes,
            runtime_classes: &n.status.runtime_classes,
            public: n.has_public_label(),
            public_address: !n.status.public_ip.is_empty(),
            taken: if labeled(n, INGRESS_LABEL) { ingress_ports(hub) } else { Vec::new() },
        };
        let nodes: Vec<_> = ordered.into_iter().map(node).collect();
        let index = nodes.iter().enumerate().map(|(i, n)| (n.name, i)).collect();
        let mut nodes = Self { hub, nodes, schedulable, index, siblings: HashMap::new() };
        containers.into_iter().for_each(|c| nodes.occupy(c));
        nodes
    }

    /// Counts a container on its node.
    fn occupy(&mut self, c: &v1::Container) {
        if c.status.node.is_empty() {
            return;
        }
        if !c.owner.is_empty() {
            let owner = (c.meta.namespace.clone(), c.owner.clone());
            *self.siblings.entry(owner).or_default().entry(c.status.node.clone()).or_default() += 1;
        }
        if let Some(i) = self.index.get(c.status.node.as_str()).filter(|_| !finished(c)) {
            let (node, spec) = (&mut self.nodes[*i], &c.spec);
            node.free_cpu_millis -= spec.resources.cpu_request_millis;
            node.free_memory_bytes -= spec.resources.memory_request_bytes;
            node.taken.extend(spec.public_ports.iter().map(|port| Taken { port: port.clone(), by: id(c) }));
        }
    }

    /// The index of the best of `nodes` for a container; `None` while its
    /// namespace is not known.
    fn pick(&self, nodes: &[Node<'_>], c: &v1::Container) -> Option<Result<usize, NoNode>> {
        let ns = self.hub.namespaces.get(c.meta.namespace.as_str())?;
        let alone = HashMap::new();
        let request = Request {
            cpu_millis: c.spec.resources.cpu_request_millis,
            memory_bytes: c.spec.resources.memory_request_bytes,
            node_selector: &c.placement.node_selector,
            runtime_class: ns.runtime_class,
            siblings: self.siblings.get(&(c.meta.namespace.clone(), c.owner.clone())).unwrap_or(&alone),
            public_ports: &c.spec.public_ports,
        };
        Some(pick(nodes, &request))
    }

    /// Whether a container without a node would get one if `old` were gone, and
    /// only then.
    pub fn blocked_by(&self, c: &v1::Container, old: &v1::Container) -> bool {
        let nodes = &self.nodes[..self.schedulable];
        let Some(node) = nodes.iter().find(|n| n.name == old.status.node) else { return false };
        let mut node = node.clone();
        node.free_cpu_millis += old.spec.resources.cpu_request_millis;
        node.free_memory_bytes += old.spec.resources.memory_request_bytes;
        node.taken.retain(|t| t.by != id(old));
        matches!(self.pick(nodes, c), Some(Err(NoNode::Taken { .. }))) && matches!(self.pick(&[node], c), Some(Ok(_)))
    }
}

/// Namespace and name of a container.
pub fn id(c: &v1::Container) -> String {
    format!("{}/{}", c.meta.namespace, c.meta.name)
}

/// The public ports of the built-in ingress.
fn ingress_ports(hub: &Hub<'_>) -> Vec<Taken> {
    let taken = |port, by| {
        let port = v1::PublicPort { port, protocol: v1::Protocol::Tcp.into(), ..Default::default() };
        Taken { port, by }
    };
    let http = [80, 443].map(|port| taken(port, "the built-in ingress".to_owned()));
    let tcp = hub.ingresses.iter().filter(|i| i.is_built_in() && i.protocol == v1::IngressProtocol::Tcp);
    let tcp = tcp.flat_map(|i| {
        let by = format!("ingress {}/{}", i.meta.namespace, i.meta.name);
        i.all_rules().iter().map(|r| taken(r.port, by.clone())).collect::<Vec<_>>()
    });
    http.into_iter().chain(tcp).collect()
}

/// Who has a port, without the names in other namespaces.
fn visible(by: &str, c: &v1::Container) -> String {
    match by.split_once('/') {
        Some((owner, _)) if owner.rsplit(' ').next() != Some(&c.meta.namespace) => "another namespace".to_owned(),
        _ => by.to_owned(),
    }
}

/// Why the namespace of a container keeps it from its public ports.
fn refused(hub: &Hub<'_>, c: &v1::Container) -> Option<String> {
    let ns = hub.namespaces.get(c.meta.namespace.as_str())?;
    let port = c.spec.public_ports.iter().find(|p| !ns.may_open(p))?;
    Some(format!("namespace {} may not open public port {port}", c.meta.namespace))
}

/// Where the public ports of a container are reached.
pub fn public_addresses(hub: &Hub<'_>, nodes: &[Arc<v1::Node>], c: &v1::Container) -> Vec<String> {
    if c.spec.public_ports.is_empty() || refused(hub, c).is_some() {
        return Vec::new();
    }
    let node = nodes.iter().find(|n| n.meta.name == c.status.node);
    node.map(|n| n.public_addresses()).unwrap_or_default()
}

/// Picks nodes for the containers of `pending` without one, spreading those of
/// one owner. `containers` are all others. Returns the names of those that
/// must not get addresses yet: their namespace may not open their public ports,
/// or the node their DaemonSet chose has none free.
pub fn schedule(
    hub: &Hub<'_>,
    nodes: &[Arc<v1::Node>],
    containers: &[Arc<v1::Container>],
    pending: &mut [v1::Container],
) -> HashSet<String> {
    let mut nodes = Nodes::new(hub, nodes, containers.iter().map(|c| &**c));
    let mut waiting = HashSet::new();
    for c in pending.iter_mut() {
        let node = nodes.index.get(c.status.node.as_str()).map(|i| &nodes.nodes[*i]);
        let taken = node.and_then(|n| n.conflict(&c.spec.public_ports));
        let taken = taken.map(|t| format!("public port {} is taken by {}", t.port, visible(&t.by, c)));
        if let Some(message) = refused(hub, c).or(taken) {
            waiting.insert(id(c));
            c.status.get_or_insert_default().message = message;
        } else {
            nodes.occupy(c);
        }
    }
    for c in pending.iter_mut().filter(|c| c.status.node.is_empty() && !waiting.contains(&id(c))) {
        let Some(picked) = nodes.pick(&nodes.nodes[..nodes.schedulable], c) else { continue };
        match picked {
            Ok(i) => {
                let status = c.status.get_or_insert_default();
                status.node = nodes.nodes[i].name.to_owned();
                status.phase = ContainerPhase::Creating.into();
                status.message.clear();
                nodes.occupy(c);
            }
            Err(mut e) => {
                if let NoNode::Taken { by, .. } = &mut e {
                    *by = visible(by, c);
                }
                let status = c.status.get_or_insert_default();
                status.phase = ContainerPhase::Pending.into();
                status.message = e.to_string();
            }
        }
    }
    waiting
}

/// The address pools of one pass, made on demand from the cluster's blocks, the
/// addresses its containers have and those cooling down.
pub struct Pools<'a> {
    cluster: &'a str,
    hub: &'a Hub<'a>,
    /// Blocks the Hub granted, which its feed may not contain yet.
    granted: &'a mut Vec<v1::IPBlock>,
    containers: &'a [Arc<v1::Container>],
    cooling: HashMap<IpAddr, SystemTime>,
    /// By namespace ID and family (4 or 6): the pool, or why it cannot grow.
    pools: HashMap<(u32, i32), Result<Allocator, String>>,
}

impl<'a> Pools<'a> {
    pub fn new(
        cluster: &'a str,
        hub: &'a Hub<'a>,
        granted: &'a mut Vec<v1::IPBlock>,
        containers: &'a [Arc<v1::Container>],
        cooling: HashMap<IpAddr, SystemTime>,
    ) -> Self {
        granted.retain(|g| !hub.blocks.iter().any(|b| b.meta.name == g.meta.name));
        Self { cluster, hub, granted, containers, cooling, pools: HashMap::new() }
    }

    /// Gives a container on a node its address pair; `grow` asks the Hub for
    /// another block. A failure becomes the container's message and is tried
    /// again in the next pass.
    pub async fn assign<Fut>(&mut self, c: &mut v1::Container, now: SystemTime, grow: impl Fn(u32, i32) -> Fut)
    where
        Fut: Future<Output = Result<v1::IPBlock, String>>,
    {
        let hub = self.hub;
        let Some(ns) = hub.namespaces.get(c.meta.namespace.as_str()) else { return };
        if c.status.node.is_empty() || !pending(c) {
            return;
        }
        let pair = self.pair(ns, &c.meta, now, grow).await;
        let status = c.status.get_or_insert_default();
        match pair {
            Ok(pair) => {
                (status.ipv4, status.ipv6) = pair;
                status.message.clear();
            }
            Err(e) => status.message = e,
        }
    }

    /// Gives a container its alias pair, from the blocks of the system
    /// namespace: they are of the Default pool.
    pub async fn assign_alias<Fut>(&mut self, c: &mut v1::Container, now: SystemTime, grow: impl Fn(u32, i32) -> Fut)
    where
        Fut: Future<Output = Result<v1::IPBlock, String>>,
    {
        let hub = self.hub;
        let Some(system) = hub.namespaces.get(SYSTEM_NAMESPACE) else { return };
        match self.pair(system, &c.meta, now, grow).await {
            Ok(pair) => {
                let status = c.status.get_or_insert_default();
                (status.alias_ipv4, status.alias_ipv6) = pair;
            }
            Err(e) => tracing::warn!(container = id(c), "alias addresses: {e}"),
        }
    }

    async fn pair<Fut>(
        &mut self,
        ns: &v1::Namespace,
        owner: &v1::Meta,
        now: SystemTime,
        grow: impl Fn(u32, i32) -> Fut,
    ) -> Result<(String, String), String>
    where
        Fut: Future<Output = Result<v1::IPBlock, String>>,
    {
        let v4 = self.allocate(ns, 4, owner, now, &grow).await?;
        Ok((v4.to_string(), self.allocate(ns, 6, owner, now, &grow).await?.to_string()))
    }

    async fn allocate<Fut>(
        &mut self,
        ns: &v1::Namespace,
        family: i32,
        owner: &v1::Meta,
        now: SystemTime,
        grow: impl Fn(u32, i32) -> Fut,
    ) -> Result<IpAddr, String>
    where
        Fut: Future<Output = Result<v1::IPBlock, String>>,
    {
        let id = (ns.namespace_id, family);
        if !self.pools.contains_key(&id) {
            let pool = self.pool(ns, family);
            self.pools.insert(id, Ok(pool));
        }
        let pool = self.pools.get_mut(&id).expect("inserted above");
        let allocator = pool.as_mut().map_err(|e| e.clone())?;
        let owner = format!("{}/{}", owner.namespace, owner.name);
        match allocator.allocate(&owner, now) {
            Err(Error::Exhausted) => {}
            r => return r.map_err(|e| e.to_string()),
        }
        let block = match grow(id.0, family).await {
            Ok(block) => block,
            Err(e) => {
                // The other containers of this pass do not ask again.
                *pool = Err(e.clone());
                return Err(e);
            }
        };
        let cidr = block.cidr.parse().map_err(|e| format!("address block {}: {e}", block.cidr))?;
        self.granted.push(block);
        allocator.add_block(cidr);
        allocator.allocate(&owner, now).map_err(|e| e.to_string())
    }

    fn pool(&self, ns: &v1::Namespace, family: i32) -> Allocator {
        let wanted = |a: &IpAddr| a.is_ipv4() == (family == 4);
        let mut pool = Allocator::default();
        for (addr, until) in self.cooling.iter().filter(|(a, _)| wanted(a)) {
            pool.cool(*addr, *until);
        }
        let blocks = self.hub.blocks.iter().copied().chain(&*self.granted);
        for b in blocks.filter(|b| b.cluster == self.cluster && b.namespace_id == ns.namespace_id) {
            if let Some(cidr) = b.cidr.parse::<IpNet>().ok().filter(|cidr| wanted(&cidr.addr())) {
                pool.add_block(cidr);
            }
        }
        for c in self.containers {
            let own = addresses(c).filter(|_| c.meta.namespace == ns.meta.name);
            for addr in own.chain(aliases(c).filter(|_| ns.meta.name == SYSTEM_NAMESPACE)).filter(wanted) {
                pool.take(addr, id(c));
            }
        }
        pool
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::time::Duration;

    use atellar_api::resource;

    use super::*;

    fn namespaces() -> Vec<Arc<v1::Resource>> {
        let block = |id: u32, cidr: &str| v1::IPBlock {
            meta: v1::Meta { name: cidr.into(), ..Default::default() }.into(),
            cluster: "eu".into(),
            namespace_id: id,
            cidr: cidr.into(),
            ..Default::default()
        };
        let ns = |id, name: &str| v1::Namespace {
            meta: v1::Meta { name: name.into(), ..Default::default() }.into(),
            namespace_id: id,
            ..Default::default()
        };
        let mut resources = vec![resource(ns(7, "web")), resource(ns(8, "other")), resource(ns(1, SYSTEM_NAMESPACE))];
        resources.extend([block(7, "10.1.0.0/30"), block(7, "fd00::/126"), block(8, "10.9.0.0/30")].map(resource));
        resources.into_iter().map(Arc::new).collect()
    }

    fn container(namespace: &str, name: &str, node: &str) -> v1::Container {
        v1::Container {
            meta: v1::Meta { name: name.into(), namespace: namespace.into(), ..Default::default() }.into(),
            owner: "deployment/api".into(),
            status: v1::ContainerStatus { node: node.into(), ..Default::default() }.into(),
            ..Default::default()
        }
    }

    #[test]
    fn schedules_pending_containers() {
        let node = |name: &str, state: NodeState, unschedulable, gib: i64| {
            let capacity = v1::NodeResources { cpu_millis: 4000, memory_bytes: gib << 30, ..Default::default() };
            let status = v1::NodeStatus { state: state.into(), capacity: capacity.into(), ..Default::default() };
            Arc::new(v1::Node {
                meta: v1::Meta { name: name.into(), ..Default::default() }.into(),
                unschedulable,
                status: status.into(),
                ..Default::default()
            })
        };
        let nodes = [
            node("a", NodeState::Ready, false, 4),
            node("b", NodeState::Ready, false, 2),
            node("cordoned", NodeState::Ready, true, 64),
            node("gone", NodeState::NotReady, false, 64),
        ];
        let needs = |mut c: v1::Container, gib: i64, phase: ContainerPhase| {
            let resources = v1::Resources { memory_request_bytes: gib << 30, ..Default::default() };
            c.spec.get_or_insert_default().resources = resources.into();
            c.status.get_or_insert_default().phase = phase.into();
            c
        };
        let resources = namespaces();
        let hub = Hub::new(&resources);
        let new = |name| needs(container("web", name, ""), 1, ContainerPhase::Pending);
        for (name, containers, mut pending, want) in [
            ("spreads", vec![], vec![new("1"), new("2"), new("3")], vec!["a", "b", "a"]),
            ("counts siblings", vec![container("web", "x", "a")], vec![new("1")], vec!["b"]),
            (
                "counts resources in use",
                vec![needs(container("other", "x", "a"), 4, ContainerPhase::Running)],
                vec![new("1"), new("2"), new("3")],
                vec!["b", "b", ""],
            ),
            (
                "a finished container uses nothing",
                vec![needs(container("other", "x", "a"), 4, ContainerPhase::Succeeded)],
                vec![new("1")],
                vec!["a"],
            ),
            (
                "a chosen node counts before it is stored",
                vec![],
                vec![needs(container("other", "x", "a"), 4, ContainerPhase::Pending), new("1")],
                vec!["a", "b"],
            ),
            ("waits for its namespace", vec![], vec![container("unknown", "x", "")], vec![""]),
        ] {
            let containers: Vec<_> = containers.into_iter().map(Arc::new).collect();
            schedule(&hub, &nodes, &containers, &mut pending);
            let got: Vec<_> = pending.iter().map(|c| c.status.node.as_str()).collect();
            assert_eq!(got, want, "{name}");
            for c in pending.iter().filter(|c| c.meta.namespace == "web") {
                let want = if c.status.node.is_empty() {
                    (ContainerPhase::Pending, "no node fits")
                } else {
                    (ContainerPhase::Creating, "")
                };
                assert!(c.status.phase == want.0 && c.status.message == want.1, "{name}: {c:?}");
            }
        }
    }

    #[test]
    fn public_ports() {
        let port = |s: &str| {
            let (port, protocol) = s.split_once('/').unwrap();
            let protocol = if protocol == "tcp" { v1::Protocol::Tcp } else { v1::Protocol::Udp };
            v1::PublicPort { port: port.parse().unwrap(), protocol: protocol.into(), ..Default::default() }
        };
        let mut resources: Vec<_> = namespaces().iter().map(|r| v1::Resource::clone(r)).collect();
        for r in &mut resources {
            if let Some(v1::__buffa::oneof::resource::Kind::Namespace(ns)) = &mut r.kind {
                ns.public_ports = vec![v1::PublicPort { end_port: 9000, ..port("1/tcp") }];
            }
        }
        let resources: Vec<_> = resources.into_iter().map(Arc::new).collect();
        let hub = Hub::new(&resources);
        let node = |name: &str, public_ip: &str, labels: &[&str]| {
            let labels = labels.iter().map(|l| ((*l).to_owned(), "true".to_owned())).collect();
            let status =
                v1::NodeStatus { state: NodeState::Ready.into(), public_ip: public_ip.into(), ..Default::default() };
            Arc::new(v1::Node {
                meta: v1::Meta { name: name.into(), labels, ..Default::default() }.into(),
                status: status.into(),
                ..Default::default()
            })
        };
        let public = v1::Node::PUBLIC_LABEL;
        let nodes = [
            node("a", "192.0.2.1", &[public]),
            node("b", "192.0.2.2", &[public, INGRESS_LABEL]),
            node("natted", "", &[public]),
            node("private", "192.0.2.4", &[]),
        ];
        let open = |namespace: &str, name: &str, node: &str, ports: &[&str]| {
            let mut c = container(namespace, name, node);
            c.spec.get_or_insert_default().public_ports = ports.iter().map(|p| port(p)).collect();
            c
        };
        let used = [open("other", "x", "a", &["80/tcp", "81/tcp"]), open("web", "old", "a", &["82/tcp"])];
        let used = used.map(Arc::new);
        for (name, c, node, message) in [
            ("free", open("web", "c", "", &["8080/tcp"]), "b", ""),
            (
                "taken on both",
                open("web", "c", "", &["80/tcp"]),
                "",
                "public port 80/tcp is taken by another namespace on a, and no other public node is free",
            ),
            ("no permission", open("web", "c", "", &["80/udp"]), "", "namespace web may not open public port 80/udp"),
            ("DaemonSet", open("web", "c", "a", &["82/tcp"]), "a", "public port 82/tcp is taken by web/old"),
            ("ingress", open("web", "c", "b", &["80/tcp"]), "b", "public port 80/tcp is taken by the built-in ingress"),
        ] {
            let mut pending = [c];
            let waiting = schedule(&hub, &nodes, &used, &mut pending);
            let [c] = pending;
            assert_eq!((c.status.node.as_str(), c.status.message.as_str()), (node, message), "{name}");
            assert_eq!(waiting.contains("web/c"), !message.is_empty() && !message.contains(" on "), "{name}");
        }

        // Only the container that has the port blocks another one.
        let occupied = Nodes::new(&hub, &nodes, used.iter().map(|c| &**c));
        for (want, wanted, old) in [(true, "82/tcp", 1), (false, "80/tcp", 1), (false, "8080/tcp", 1)] {
            let mut new = open("web", "new", "", &[wanted, "443/tcp"]);
            new.owner = "deployment/api".into();
            assert_eq!(occupied.blocked_by(&new, &used[old]), want, "{wanted}");
        }
        for (by, want) in [
            ("web/x", "web/x"),
            ("ingress web/x", "ingress web/x"),
            ("my-web/x", "another namespace"),
            ("the built-in ingress", "the built-in ingress"),
        ] {
            assert_eq!(visible(by, &used[1]), want);
        }
        let addresses = |c: &v1::Container| public_addresses(&hub, &nodes, c);
        assert_eq!(addresses(&used[1]), ["192.0.2.1"]);
        assert!(
            addresses(&open("web", "c", "a", &["80/udp"])).is_empty()
                && addresses(&open("web", "c", "a", &[])).is_empty()
        );
    }

    #[tokio::test]
    async fn assigns_addresses() {
        let resources = namespaces();
        let hub = Hub::new(&resources);
        let now = SystemTime::now();
        let used = {
            let mut c = container("web", "old", "n1");
            c.status.get_or_insert_default().ipv4 = "10.1.0.1".into();
            Arc::new(c)
        };
        let cooling =
            [("10.1.0.0", 60), ("10.1.0.2", 0)].map(|(a, s)| (a.parse().unwrap(), now + Duration::from_secs(s))).into();
        let (mut granted, containers) = (Vec::new(), [used]);
        let mut pools = Pools::new("eu", &hub, &mut granted, &containers, cooling);

        let asked = RefCell::new(Vec::new());
        let grow = |id, family| {
            asked.borrow_mut().push((id, family));
            let first = asked.borrow().len() == 1;
            async move {
                let cidr = "10.2.0.0/32".to_owned();
                let block = v1::IPBlock { cluster: "eu".into(), namespace_id: id, cidr, ..Default::default() };
                if first { Ok(block) } else { Err("no Hub".to_owned()) }
            }
        };
        let mut got = Vec::new();
        for name in ["a", "b", "c", "d", "e"] {
            let mut c = container("web", name, "n1");
            pools.assign(&mut c, now, grow).await;
            got.push((c.status.ipv4.clone(), c.status.message.clone()));
        }
        let want = [("10.1.0.2", ""), ("10.1.0.3", ""), ("10.2.0.0", ""), ("", "no Hub"), ("", "no Hub")];
        assert_eq!(got, want.map(|(a, m)| (a.to_owned(), m.to_owned())));
        assert_eq!(*asked.borrow(), [(7, 4), (7, 4)], "a refused block was asked for again");

        let mut host = container("web", "host", "n1");
        host.spec.get_or_insert_default().host_network = true;
        for mut c in [host, container("web", "waiting", ""), container("unknown", "x", "n1")] {
            pools.assign(&mut c, now, grow).await;
            assert_eq!((c.status.ipv4.as_str(), c.status.message.as_str()), ("", ""));
        }
        assert_eq!(granted.len(), 1);
    }

    #[tokio::test]
    async fn assigns_aliases_of_the_default_pool() {
        let block = |namespace_id, cidr: &str| {
            Arc::new(resource(v1::IPBlock {
                cluster: "eu".into(),
                namespace_id,
                cidr: cidr.into(),
                ..Default::default()
            }))
        };
        let mut resources = namespaces();
        resources.extend([block(1, "10.3.0.0/30"), block(1, "fd03::/126"), block(7, "10.1.0.0/24")]);
        let hub = Hub::new(&resources);
        // The alias of a Private container and the address of a system one.
        let taken = |namespace: &str, change: fn(&mut v1::ContainerStatus)| {
            let mut c = container(namespace, "old", "n1");
            change(c.status.get_or_insert_default());
            Arc::new(c)
        };
        let containers = [
            taken("private", |s| (s.alias_ipv4, s.alias_ipv6) = ("10.3.0.1".into(), "fd03::1".into())),
            taken(SYSTEM_NAMESPACE, |s| (s.ipv4, s.ipv6) = ("10.3.0.2".into(), "fd03::2".into())),
        ];
        let mut granted = Vec::new();
        let mut pools = Pools::new("eu", &hub, &mut granted, &containers, HashMap::new());
        let mut c = container("private", "new", "n1");
        pools.assign_alias(&mut c, SystemTime::now(), async |_, _| Err("no Hub".to_owned())).await;
        let status = &c.status;
        assert!(status.alias_ipv4.starts_with("10.3.0.") && status.alias_ipv6.starts_with("fd03::"), "{status:?}");
        assert!(!containers.iter().any(|c| {
            [&c.status.ipv4, &c.status.alias_ipv4].contains(&&status.alias_ipv4)
                || [&c.status.ipv6, &c.status.alias_ipv6].contains(&&status.alias_ipv6)
        }));
        assert_eq!(status.ipv4, "");
    }
}
