//! Loads the eBPF data plane (`crates/datapath-ebpf`), keeps its maps pinned in
//! bpffs, attaches its programs and fills its maps.
//!
//! All calls are short, blocking syscalls, except [`Datapath::open`], which
//! waits for the verifier.

mod attach;
mod flows;
mod maps;
mod sys;
#[cfg(test)]
mod tests;

use std::{
    fs, io,
    net::Ipv4Addr,
    os::unix::fs::DirBuilderExt as _,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, bail};
use atellar_api::v1;
pub use atellar_datapath_abi::{ENCAP_PORT, FlowKind, HOST_MAC, Path as NodePath, Reason};
use atellar_datapath_abi::{
    Endpoint as EndpointValue, Node as NodeValue, RemoteKey, Route as RouteValue, SvcKey, SvcValue, Vrf,
};
use aya::{
    Ebpf, EbpfLoader,
    maps::{HashMap, LpmTrie, Map, MapData, MapError},
    programs::Program,
};

pub use crate::{
    flows::{Flow, Flows},
    maps::{Endpoint, Endpoints, Namespace, Node, Route, Service},
};

/// The programs, built by build.rs.
static OBJECT: &[u8] = aya::include_bytes_aligned!(concat!(env!("OUT_DIR"), "/atellar-datapath-ebpf"));

/// The routing domain shared by all Default namespaces.
pub const DEFAULT_DOMAIN: u32 = 1;

/// Where a node pins the datapath maps and links; the agent owns them, DNS
/// reads `endpoints_local` from there.
pub const PIN_DIR: &str = "/sys/fs/bpf/atellar";

/// The routing domain of a namespace: [`DEFAULT_DOMAIN`] for every Default
/// namespace, the namespace ID for a Private one (never equal to
/// [`DEFAULT_DOMAIN`], which is the system namespace's own ID).
pub fn domain_id(ns: &v1::Namespace) -> u32 {
    if ns.network_type == v1::NetworkType::Private { ns.namespace_id } else { DEFAULT_DOMAIN }
}

/// The loaded data plane of a node. Dropping it leaves the pinned maps and the
/// attached programs in place.
pub struct Datapath {
    programs: Ebpf,
    links: PathBuf,
    endpoints_local: HashMap<MapData, u32, EndpointValue>,
    domains: HashMap<MapData, u32, u32>,
    ns_vrf: HashMap<MapData, u32, Vrf>,
    remote: LpmTrie<MapData, RemoteKey, RouteValue>,
    nodes: HashMap<MapData, u32, NodeValue>,
    cgroup_domain: HashMap<MapData, u64, u32>,
    services: HashMap<MapData, SvcKey, SvcValue>,
}

impl Datapath {
    /// Loads the programs with the maps pinned under `pin_dir` ([`PIN_DIR`] on a
    /// node), so an agent restart keeps all state. `backbone_ip` is the node's
    /// backbone address, the source of encapsulated packets. Maps of an older
    /// layout version are replaced by empty ones; fill them before attaching,
    /// attached programs keep the old maps until then.
    pub fn open(pin_dir: &Path, backbone_ip: Ipv4Addr) -> anyhow::Result<Self> {
        let maps = maps::dir(pin_dir);
        let links = pin_dir.join("links");
        for dir in [&maps, &links] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .with_context(|| format!("create {}", dir.display()))?;
        }
        let mut programs = EbpfLoader::new()
            .default_map_pin_directory(&maps)
            .override_global("BACKBONE_IP", &maps::ipv4(backbone_ip), true)
            .load(OBJECT)
            .context("load datapath")?;
        for (name, program) in programs.programs_mut() {
            match program {
                Program::SchedClassifier(p) => p.load(),
                Program::CgroupSockAddr(p) => p.load(),
                _ => bail!("program {name} has an unexpected type"),
            }
            .with_context(|| format!("load program {name}"))?;
        }
        // Old maps stay until the new programs load, so a failed upgrade keeps them.
        remove_old_maps(pin_dir, &maps).context("remove old maps")?;
        attach::sweep(&links).context("sweep links")?;
        Ok(Self {
            links,
            endpoints_local: take(&mut programs, "endpoints_local")?,
            domains: take(&mut programs, "domains")?,
            ns_vrf: take(&mut programs, "ns_vrf")?,
            remote: take(&mut programs, "remote")?,
            nodes: take(&mut programs, "nodes")?,
            cgroup_domain: take(&mut programs, "cgroup_domain")?,
            services: take(&mut programs, "services")?,
            programs,
        })
    }
}

fn take<M: TryFrom<Map, Error = MapError>>(programs: &mut Ebpf, name: &str) -> anyhow::Result<M> {
    let map = programs.take_map(name).with_context(|| format!("no map {name}"))?;
    map.try_into().with_context(|| format!("map {name}"))
}

fn remove_old_maps(pin_dir: &Path, current: &Path) -> io::Result<()> {
    for entry in fs::read_dir(pin_dir)? {
        let entry = entry?;
        if entry.file_name().as_encoded_bytes().starts_with(b"maps-v") && entry.path() != current {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}
