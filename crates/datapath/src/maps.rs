//! What the agent puts into the maps, and read access to the endpoints for DNS.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, ensure};
use atellar_datapath_abi::{
    Endpoint as EndpointValue, MAPS_VERSION, Mac, NS_STACK, Node as NodeValue, REMOTE_DOMAIN_BITS, RemoteKey,
    Route as RouteValue, SvcKey, SvcValue, Vrf,
};
use aya::maps::{HashMap, Map, MapData, MapError, lpm_trie::Key};
use aya_obj::generated::BPF_F_RDONLY;
use ipnet::IpNet;

use crate::{Datapath, NodePath, sys};

/// A container on this node, keyed by its host veth ifindex.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub namespace_id: u32,
    pub ipv4: Ipv4Addr,
    pub ipv6: Ipv6Addr,
    pub mac: [u8; 6],
    /// Egress limit in bytes per second, 0 = unlimited.
    pub bandwidth: u64,
}

/// Where decapsulated packets of a namespace go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Namespace {
    /// The atl-tx device of the namespace's domain.
    pub tx_ifindex: u32,
    /// The domain's conntrack zone.
    pub zone: u16,
    /// Decapsulate through the stack (Default namespaces).
    pub stack: bool,
}

/// Sends a remote prefix to the node hosting it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    /// Backbone IP.
    pub node: Ipv4Addr,
    pub namespace_id: u32,
}

/// A known peer node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node {
    pub path: NodePath,
    /// The device its packets must arrive on.
    pub ifindex: u32,
}

/// A vip Service address in a routing domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Service {
    pub domain_id: u32,
    /// IPPROTO_TCP or IPPROTO_UDP.
    pub proto: u8,
    pub addr: SocketAddr,
}

/// The directory of the current maps.
pub(crate) fn dir(pin_dir: &Path) -> PathBuf {
    pin_dir.join(format!("maps-v{MAPS_VERSION}"))
}

/// An IPv4 address as the maps hold it, in network order.
pub(crate) fn ipv4(ip: Ipv4Addr) -> u32 {
    u32::from_ne_bytes(ip.octets())
}

/// Makes deletes repeatable: a missing key is not an error.
fn deleted(result: Result<(), MapError>) -> anyhow::Result<()> {
    match result {
        Err(MapError::SyscallError(e)) if e.io_error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}

fn found<V>(result: Result<V, MapError>) -> anyhow::Result<Option<V>> {
    match result {
        Err(MapError::KeyNotFound) => Ok(None),
        result => Ok(Some(result?)),
    }
}

impl Datapath {
    pub fn set_endpoint(&mut self, ifindex: u32, e: &Endpoint) -> anyhow::Result<()> {
        ensure!(e.ipv6.to_ipv4_mapped().is_none(), "invalid endpoint {e:?}");
        let value = EndpointValue {
            namespace_id: e.namespace_id,
            ipv4: ipv4(e.ipv4),
            ipv6: IpAddr::from(e.ipv6).into(),
            mac: Mac::new(e.mac),
            bandwidth: e.bandwidth,
            ..Default::default()
        };
        Ok(self.endpoints_local.insert(&ifindex, &value, 0)?)
    }

    pub fn delete_endpoint(&mut self, ifindex: u32) -> anyhow::Result<()> {
        deleted(self.endpoints_local.remove(&ifindex))
    }

    /// Maps an atl-tx or VRF device to its routing domain.
    pub fn set_domain(&mut self, ifindex: u32, domain_id: u32) -> anyhow::Result<()> {
        Ok(self.domains.insert(&ifindex, &domain_id, 0)?)
    }

    pub fn delete_domain(&mut self, ifindex: u32) -> anyhow::Result<()> {
        deleted(self.domains.remove(&ifindex))
    }

    pub fn set_namespace(&mut self, id: u32, ns: Namespace) -> anyhow::Result<()> {
        let flags = if ns.stack { NS_STACK } else { 0 };
        Ok(self.ns_vrf.insert(&id, &Vrf { tx_ifindex: ns.tx_ifindex, zone: ns.zone, flags, _pad: 0 }, 0)?)
    }

    pub fn delete_namespace(&mut self, id: u32) -> anyhow::Result<()> {
        deleted(self.ns_vrf.remove(&id))
    }

    pub fn set_route(&mut self, domain_id: u32, prefix: IpNet, r: Route) -> anyhow::Result<()> {
        let value = RouteValue { node: ipv4(r.node), namespace_id: r.namespace_id };
        Ok(self.remote.insert(&remote_key(domain_id, prefix), &value, 0)?)
    }

    pub fn delete_route(&mut self, domain_id: u32, prefix: IpNet) -> anyhow::Result<()> {
        deleted(self.remote.remove(&remote_key(domain_id, prefix)))
    }

    pub fn set_node(&mut self, backbone_ip: Ipv4Addr, n: Node) -> anyhow::Result<()> {
        let value = NodeValue { ingress_ifindex: n.ifindex, path: n.path, ..Default::default() };
        Ok(self.nodes.insert(&ipv4(backbone_ip), &value, 0)?)
    }

    pub fn delete_node(&mut self, backbone_ip: Ipv4Addr) -> anyhow::Result<()> {
        deleted(self.nodes.remove(&ipv4(backbone_ip)))
    }

    /// Puts the sockets of a container cgroup into a routing domain.
    pub fn set_cgroup_domain(&mut self, cgroup_id: u64, domain_id: u32) -> anyhow::Result<()> {
        Ok(self.cgroup_domain.insert(&cgroup_id, &domain_id, 0)?)
    }

    pub fn delete_cgroup_domain(&mut self, cgroup_id: u64) -> anyhow::Result<()> {
        deleted(self.cgroup_domain.remove(&cgroup_id))
    }

    /// Sets the backends of a vip Service. A connection gets a random local
    /// backend, or a random remote one when there is no local backend.
    pub fn set_service(&mut self, s: &Service, local: &[SocketAddr], remote: &[SocketAddr]) -> anyhow::Result<()> {
        let count = u16::try_from(local.len() + remote.len())
            .with_context(|| format!("service {}: too many backends", s.addr))?;
        let is_ipv4 = |a: &SocketAddr| a.ip().to_canonical().is_ipv4();
        for b in local.iter().chain(remote) {
            ensure!(is_ipv4(b) == is_ipv4(&s.addr), "service {}: backend {b} has another address family", s.addr);
        }
        let mut key = service_key(s);
        let old = found(self.services.get(&key, 0))?.map_or(0, |v| v.count);
        // Backends first, then the count, then stale slots, so a concurrent
        // connect only ever picks a valid backend.
        for (slot, b) in (1..).zip(local.iter().chain(remote)) {
            key.slot = slot;
            let value = SvcValue { addr: b.ip().into(), port: b.port().to_be(), ..Default::default() };
            self.services.insert(&key, &value, 0)?;
        }
        key.slot = 0;
        self.services.insert(&key, &SvcValue { count, local: local.len() as u16, ..Default::default() }, 0)?;
        self.delete_slots(key, count + 1, old)
    }

    pub fn delete_service(&mut self, s: &Service) -> anyhow::Result<()> {
        let key = service_key(s);
        match found(self.services.get(&key, 0))? {
            Some(old) => self.delete_slots(key, 0, old.count),
            None => Ok(()),
        }
    }

    fn delete_slots(&mut self, mut key: SvcKey, from: u16, to: u16) -> anyhow::Result<()> {
        for slot in from..=to {
            key.slot = slot.into();
            deleted(self.services.remove(&key))?;
        }
        Ok(())
    }
}

/// IPv4 prefixes are stored IPv4-mapped; the prefix length also covers the domain ID.
fn remote_key(domain_id: u32, prefix: IpNet) -> Key<RemoteKey> {
    let mapped = if prefix.addr().is_ipv4() { 96 } else { 0 };
    let bits = REMOTE_DOMAIN_BITS + mapped + u32::from(prefix.prefix_len());
    Key::new(bits, RemoteKey { domain_id, addr: prefix.network().into() })
}

/// The slot 0 key of a service.
fn service_key(s: &Service) -> SvcKey {
    SvcKey {
        domain_id: s.domain_id,
        addr: s.addr.ip().into(),
        port: s.addr.port().to_be(),
        proto: s.proto,
        ..Default::default()
    }
}

/// Read-only access to the agent's pinned `endpoints_local` map for processes
/// that identify containers by interface, such as the DNS server.
pub struct Endpoints(pub(crate) HashMap<MapData, u32, EndpointValue>);

impl Endpoints {
    pub fn open(pin_dir: &Path) -> anyhow::Result<Self> {
        let path = dir(pin_dir).join("endpoints_local");
        let map = sys::open_pinned(&path, BPF_F_RDONLY).with_context(|| format!("open {}", path.display()))?;
        Ok(Self(Map::from_map_data(MapData::from_fd(map)?)?.try_into()?))
    }

    /// The endpoint of a host veth, if there is one.
    pub fn lookup(&self, ifindex: u32) -> anyhow::Result<Option<Endpoint>> {
        Ok(found(self.0.get(&ifindex, 0))?.map(|v| Endpoint {
            namespace_id: v.namespace_id,
            ipv4: Ipv4Addr::from(v.ipv4.to_ne_bytes()),
            ipv6: v.ipv6.into(),
            mac: v.mac.octets(),
            bandwidth: v.bandwidth,
        }))
    }
}

#[cfg(test)]
mod tests {
    use atellar_datapath_abi::Addr;

    use super::*;

    #[test]
    fn remote_keys() {
        for (prefix, bits, addr) in [
            ("10.1.2.0/24", 32 + 96 + 24, "10.1.2.0"),
            ("10.1.2.3/24", 32 + 96 + 24, "10.1.2.0"), // masked
            ("10.1.2.3/32", 32 + 128, "10.1.2.3"),
            ("fd00:1::/64", 32 + 64, "fd00:1::"),
            ("::/0", 32, "::"),
            ("0.0.0.0/0", 32 + 96, "0.0.0.0"),
        ] {
            let key = remote_key(9, prefix.parse().unwrap());
            assert_eq!(key.prefix_len(), bits, "{prefix}");
            let data = key.data();
            assert_eq!(data, RemoteKey { domain_id: 9, addr: addr.parse::<IpAddr>().unwrap().into() }, "{prefix}");
        }
    }

    #[test]
    fn service_keys() {
        let key = service_key(&Service { domain_id: 1, proto: 6, addr: "10.96.0.10:443".parse().unwrap() });
        // Port in network order, IPv4 address IPv4-mapped, as connect4 builds it.
        assert_eq!(key.port.to_ne_bytes(), [0x01, 0xbb]);
        assert_eq!(key.addr, Addr::v4(u32::from_ne_bytes([10, 96, 0, 10])));
        assert_eq!((key.domain_id, key.proto, key.slot), (1, 6, 0));
    }
}
