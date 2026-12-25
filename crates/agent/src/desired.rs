//! What the Manager wants on the node.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, ensure};
use atellar_api::{ResourceKind, domain_id, v1};
use atellar_stream::Items;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// A container of the node and the namespace it runs in. Its saved form lets an
/// agent that restarts while the Manager is unreachable supervise what runs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Assignment {
    pub container: v1::Container,
    pub namespace: v1::Namespace,
}

impl Assignment {
    /// Leaves out what changes with every report of the node, so that its own
    /// reports are no change to it when they come back.
    fn new(container: &v1::Container, namespace: &v1::Namespace) -> Self {
        let mut container = container.clone();
        let addresses = container.status.take().unwrap_or_default();
        container.status =
            v1::ContainerStatus { ipv4: addresses.ipv4, ipv6: addresses.ipv6, ..Default::default() }.into();
        if let Some(meta) = container.meta.as_option_mut() {
            meta.resource_version = 0;
            meta.update_time = Default::default();
        }
        Self { container, namespace: namespace.clone() }
    }

    pub fn id(&self) -> String {
        runtime_id(&self.container.meta)
    }

    /// The routing domain of its network; `None` in the host's network.
    pub fn domain(&self) -> Option<u32> {
        (!self.container.spec.host_network).then(|| domain_id(&self.namespace))
    }

    /// Whether a running container is still what is wanted; anything else
    /// recreates it. Labels or the egress of its namespace do not matter.
    pub fn same(&self, wanted: &Self) -> bool {
        let network = |a: &Self| {
            let (status, namespace) = (&a.container.status, &a.namespace);
            (status.ipv4.clone(), status.ipv6.clone(), namespace.namespace_id, domain_id(namespace))
        };
        self.container.spec == wanted.container.spec
            && self.namespace.runtime_class == wanted.namespace.runtime_class
            && network(self) == network(wanted)
    }

    /// Whether the Manager recreates it elsewhere when its node is lost.
    pub fn movable(&self) -> bool {
        self.container.failure_policy != v1::FailurePolicy::Stay
    }

    /// Reads the saved assignment of a container.
    pub fn load(state_dir: &Path, id: &str) -> Result<Self> {
        let saved: Self = serde_json::from_slice(&fs::read(spec_path(state_dir, id))?)?;
        ensure!(saved.id() == id, "the saved spec of {id} is of {}", saved.id());
        Ok(saved)
    }

    pub fn save(&self, state_dir: &Path) -> Result<()> {
        atellar_host::write_private(&spec_path(state_dir, &self.id()), &serde_json::to_vec(self)?)
    }
}

/// All saved containers.
pub fn saved_assignments(state_dir: &Path) -> Vec<Assignment> {
    let files = fs::read_dir(state_dir.join("containers")).into_iter().flatten().flatten();
    let ids = files.filter_map(|f| Some(f.file_name().to_str()?.strip_suffix(".json")?.to_owned()));
    ids.filter_map(|id| Assignment::load(state_dir, &id).ok()).collect()
}

/// The containerd ID of a container: names are unique per namespace, and both
/// only use [a-z0-9-].
pub fn runtime_id(meta: &v1::Meta) -> String {
    format!("{}_{}", meta.namespace, meta.name)
}

pub fn spec_path(state_dir: &Path, id: &str) -> PathBuf {
    state_dir.join("containers").join(format!("{id}.json"))
}

/// The host side veth of a container: "atl" and 12 hex digits, within the 15
/// bytes of an interface name.
pub fn veth_name(id: &str) -> String {
    format!("atl{}", hex::encode(&Sha256::digest(id)[..6]))
}

/// The last complete state from the Manager.
#[derive(Default)]
pub struct Desired {
    /// By runtime ID.
    pub containers: HashMap<String, Arc<Assignment>>,
    /// The Configs and Secrets, by stream key.
    pub data: Items,
    /// The nodes of the cluster.
    pub nodes: Vec<String>,
    pub network: Network,
}

/// The part of the desired state that is about the network.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Network {
    /// The namespaces with a container in their own network, by namespace ID.
    pub namespaces: HashMap<u32, v1::Namespace>,
    /// The host veths of the containers.
    pub veths: HashSet<String>,
    pub routes: Vec<v1::Route>,
    pub services: Vec<v1::ServiceEntry>,
    /// The containers that AccessGrants open to the Default domain.
    pub exports: Vec<v1::Export>,
    /// The containers with public ports, by runtime ID.
    pub public: BTreeMap<String, Assignment>,
    pub peers: Vec<v1::Peer>,
    pub relays: Vec<v1::RelaySession>,
    pub policy: Option<v1::PolicySet>,
}

impl Network {
    /// Keeps the interface of a container and what it needs.
    pub fn include(&mut self, id: &str, assignment: Option<&Assignment>) {
        self.veths.insert(veth_name(id));
        if let Some(a) = assignment.filter(|a| a.domain().is_some()) {
            self.namespaces.entry(a.namespace.namespace_id).or_insert_with(|| a.namespace.clone());
            if !a.container.spec.public_ports.is_empty() {
                self.public.insert(id.to_owned(), a.clone());
            }
        }
    }
}

impl Desired {
    pub fn new(items: &Items) -> Self {
        let mut desired = Self::default();
        let mut namespaces = HashMap::new();
        let mut containers = Vec::new();
        let network = &mut desired.network;
        // In a fixed order: equal states are equal.
        for (key, resource) in items.iter().collect::<BTreeMap<_, _>>() {
            match &resource.kind {
                Some(ResourceKind::Config(_) | ResourceKind::Secret(_)) => {
                    desired.data.insert(key.clone(), resource.clone());
                }
                Some(ResourceKind::Namespace(ns)) => {
                    namespaces.insert(ns.meta.name.as_str(), ns);
                }
                Some(ResourceKind::Container(c)) => containers.push(c),
                Some(ResourceKind::Route(r)) => network.routes.push((**r).clone()),
                Some(ResourceKind::ServiceEntry(s)) => network.services.push((**s).clone()),
                Some(ResourceKind::Export(e)) => network.exports.push((**e).clone()),
                Some(ResourceKind::Peer(p)) => network.peers.push((**p).clone()),
                Some(ResourceKind::RelaySession(r)) => network.relays.push((**r).clone()),
                Some(ResourceKind::ClusterConfig(c)) => desired.nodes.clone_from(&c.nodes),
                Some(ResourceKind::PolicySet(p)) => network.policy = Some((**p).clone()),
                _ => {}
            }
        }
        for c in containers {
            // It runs once its namespace is known.
            let Some(ns) = namespaces.get(c.meta.namespace.as_str()) else { continue };
            let assignment = Assignment::new(c, ns);
            desired.containers.insert(assignment.id(), assignment.into());
        }
        desired
    }
}

#[cfg(test)]
mod tests {
    use atellar_api::resource;

    use super::*;
    use crate::tests::{assignment, container, map, namespace};

    #[test]
    fn same_containers() {
        type Change = fn(&mut Assignment);
        let cases: [(&str, Change, bool); 8] = [
            ("nothing", |_| {}, true),
            ("labels", |a| a.container.meta.get_or_insert_default().labels = map([("a", "b".into())]), true),
            ("egress", |a| a.namespace.internet_egress = true, true),
            ("image", |a| a.container.spec.get_or_insert_default().image = "nginx:2".into(), false),
            ("address", |a| a.container.status.get_or_insert_default().ipv4 = "10.128.0.9".into(), false),
            ("namespace", |a| a.namespace.namespace_id = 8, false),
            ("domain", |a| a.namespace.network_type = v1::NetworkType::Private.into(), false),
            ("runtime class", |a| a.namespace.runtime_class = v1::RuntimeClass::Gvisor.into(), false),
        ];
        let old = assignment(container("api"));
        for (name, change, want) in cases {
            let mut new = old.clone();
            change(&mut new);
            assert_eq!(old.same(&new), want, "{name}");
        }
    }

    #[test]
    fn reads_a_sync() {
        let config = v1::Config { data: map([("k", "v".into())]), ..Default::default() };
        let mut other = container("x");
        other.meta.get_or_insert_default().namespace = "unknown".into();
        let desired = Desired::new(&Items::from([
            ("namespaces//web".into(), resource(namespace()).into()),
            ("containers/web/api".into(), resource(container("api")).into()),
            ("containers/unknown/x".into(), resource(other).into()),
            ("configs/web/app".into(), resource(config).into()),
            ("routes/r".into(), resource(v1::Route { domain_id: 1, ..Default::default() }).into()),
            ("exports/e".into(), resource(v1::Export { domain_id: 7, ..Default::default() }).into()),
            ("peers/n2".into(), resource(v1::Peer { node: "n2".into(), ..Default::default() }).into()),
        ]));
        assert_eq!(desired.containers.keys().collect::<Vec<_>>(), ["web_api"]);
        assert_eq!(desired.data.keys().collect::<Vec<_>>(), ["configs/web/app"]);
        let network = &desired.network;
        assert_eq!((network.routes.len(), network.exports.len(), network.peers.len()), (1, 1, 1));
    }

    #[test]
    fn own_reports_change_nothing() {
        let desired = |version, phase: v1::ContainerPhase| {
            let mut c = container("api");
            c.status.get_or_insert_default().phase = phase.into();
            let meta = c.meta.get_or_insert_default();
            meta.resource_version = version;
            meta.update_time = atellar_api::timestamp(std::time::SystemTime::now()).into();
            Desired::new(&Items::from([
                ("namespaces//web".into(), resource(namespace()).into()),
                ("containers/web/api".into(), resource(c).into()),
            ]))
        };
        let (old, new) = (desired(1, v1::ContainerPhase::Creating), desired(2, v1::ContainerPhase::Running));
        assert_eq!(old.containers, new.containers);
        assert_eq!(old.containers["web_api"].container.status.ipv4, "10.128.0.5");
    }

    #[test]
    fn saved_specs() {
        let dir = tempfile::tempdir().unwrap();
        let api = assignment(container("api"));
        api.save(dir.path()).unwrap();
        assert_eq!(Assignment::load(dir.path(), "web_api").unwrap(), api);
        assert!(Assignment::load(dir.path(), "web_db").is_err());
        assert_eq!(saved_assignments(dir.path()), [api]);
        fs::rename(spec_path(dir.path(), "web_api"), spec_path(dir.path(), "web_db")).unwrap();
        assert!(Assignment::load(dir.path(), "web_db").is_err(), "a spec of another container");
        // What version 1 wrote.
        let json = r#"{"container":{"meta":{"name":"api","namespace":"web","resourceVersion":"7","createTime":"2026-01-02T03:04:05.123Z"},"spec":{"image":"nginx","restartPolicy":"RESTART_POLICY_NO","env":[{"name":"A","value":"1"}],"resources":{"memoryLimitBytes":"67108864"}},"status":{"phase":"CONTAINER_PHASE_CREATING","ipv4":"10.128.0.5","ipv6":"fd00::5"}},"namespace":{"meta":{"name":"web"},"networkType":"NETWORK_TYPE_PRIVATE","namespaceId":7}}"#;
        fs::write(spec_path(dir.path(), "web_api"), json).unwrap();
        let old = Assignment::load(dir.path(), "web_api").unwrap();
        assert_eq!((old.domain(), old.container.spec.resources.memory_limit_bytes), (Some(7), 64 << 20));
        assert_eq!((old.container.spec.env.len(), old.container.meta.resource_version), (1, 7));
    }

    #[test]
    fn interface_names() {
        // The names must not change, so that running containers keep theirs.
        assert_eq!(veth_name("web_api"), "atl70f1e97bc20f");
    }
}
