//! Routing domains and container interfaces on a node.
//!
//! A routing domain is a VRF device `atl-vrf<domain>` with its own routing
//! table (1000 + zone) and a dummy device `atl-tx<domain>` enslaved to it. The
//! table holds:
//!
//! - a /32 and /128 route to the host veth of every local container
//! - one route per remote prefix to atl-tx ([`Endpoints::set_remote`]), where
//!   to_remote encapsulates the packet
//! - with egress, copies of the host's default routes (the leak to the uplink)
//! - an unreachable default route with the lowest priority, so a lookup never
//!   falls through to the host's tables
//!
//! A container is a veth pair: eth0 in its network namespace, `atl<suffix>` on
//! the host enslaved to the VRF. No ARP or NDP is needed in either direction:
//! neighbor entries are static on both sides.
#![cfg(target_os = "linux")]

mod netns;
pub mod rtnl;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use atellar_datapath_abi::{HOST_MAC, PUBLIC_MARK};
use ipnet::IpNet;
use nix::libc;
use rtnetlink::{
    LinkDummy, LinkUnspec, LinkVeth, LinkVrf, RouteMessageBuilder,
    packet_route::{
        AddressFamily,
        link::{InfoData, InfoKind, InfoVeth, LinkMessage},
        route::{
            RouteAddress, RouteAttribute, RouteFlags, RouteMessage, RouteNextHopFlags, RouteProtocol, RouteScope,
            RouteType,
        },
        rule::{RuleAction, RuleAttribute, RuleMessage},
    },
};
use tokio::task::JoinSet;

use netns::in_netns;
pub use netns::{delete_netns, new_netns};
use rtnl::{Link, Rtnl};

/// MTU of container interfaces: the WireGuard MTU (1420) minus the
/// encapsulation overhead (36) is 1384; the rest is headroom.
pub const MTU: u32 = 1329;

/// The node's DNS addresses, present on every VRF device.
pub const DNS4: Ipv4Addr = Ipv4Addr::new(169, 254, 1, 53);
pub const DNS6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0xa7e1, 0, 0, 0, 0, 0, 0x53);

const GATEWAYS: [IpAddr; 2] =
    [IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1)), IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1))];
const FAMILIES: [AddressFamily; 2] = [AddressFamily::Inet, AddressFamily::Inet6];

const TABLE_BASE: u32 = 1000;
const TABLE_MAIN: u32 = libc::RT_TABLE_MAIN as u32;
const TABLE_LOCAL: u32 = libc::RT_TABLE_LOCAL as u32;
/// The kernel adds the l3mdev rule at 1000 with the first VRF. The zone fwmark
/// rules come before it: a granted connection continues in the domain of its
/// mark, not in that of its interface (replies of internet egress have no
/// domain interface at all). The local table follows, moved from 0 so that host
/// addresses never capture traffic of a domain whose addresses overlap them.
const MARK_RULE_PRIORITY: u32 = 999;
/// In front of the zone fwmark rules, see [`Endpoints::confine`].
const CONFINE_RULE_PRIORITIES: [u32; 2] = [997, 998];
const LOCAL_RULE_PRIORITY: u32 = 1002;
/// The lowest route priority.
const UNREACHABLE_METRIC: u32 = 4278198272;

/// A routing domain on the node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Domain {
    /// Namespace ID of a Private domain, 1 for the Default domain.
    pub id: u32,
    /// Node-local conntrack zone, from 1; also selects the routing table.
    pub zone: u16,
    /// Internet egress through the host's default routes.
    pub egress: bool,
    /// Containers with public ports.
    pub public: bool,
}

/// The interface indexes of a routing domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Links {
    pub vrf: u32,
    pub tx: u32,
}

/// The network interface of a container.
#[derive(Clone, Debug)]
pub struct Container {
    /// Host side veth: "atl" and a suffix chosen by the caller, at most 15 bytes.
    pub host_name: String,
    /// Path of the container's network namespace.
    pub netns: PathBuf,
    pub domain: u32,
    pub ipv4: Ipv4Addr,
    pub ipv6: Ipv6Addr,
    /// It runs with a network stack of its own (gVisor), which took the addresses
    /// out of the namespace. Back there, the kernel would refuse its connections.
    pub own_stack: bool,
}

/// What exists on the node.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inventory {
    /// Routing domains and their zones; `None` when the VRF is gone and only
    /// atl-tx is left.
    pub zones: BTreeMap<u32, Option<u16>>,
    /// Host side veths.
    pub veths: Vec<String>,
}

/// The container MAC derived from its IPv4 address: 02:a7 and the four
/// address bytes.
pub fn mac(ipv4: Ipv4Addr) -> [u8; 6] {
    let [a, b, c, d] = ipv4.octets();
    [0x02, 0xa7, a, b, c, d]
}

/// Name of the VRF device of a routing domain.
pub fn vrf_name(domain: u32) -> String {
    format!("atl-vrf{domain}")
}

fn tx_name(domain: u32) -> String {
    format!("atl-tx{domain}")
}

/// Plumbs routing domains and containers in the network namespace of the
/// thread that opened it. Every operation can be repeated: it creates what is
/// missing and adjusts what differs.
pub struct Endpoints {
    host: Rtnl,
    /// Drives the netlink socket.
    _connection: JoinSet<()>,
}

impl Endpoints {
    pub fn open() -> Result<Self> {
        let (connection, host) = Rtnl::connect()?;
        let mut tasks = JoinSet::new();
        tasks.spawn(connection);
        Ok(Self { host, _connection: tasks })
    }

    /// Creates or updates a routing domain. With egress the domain's default
    /// routes are copies of the host's, so call it again when those change.
    pub async fn ensure_domain(&self, d: Domain) -> Result<Links> {
        if d.zone == 0 {
            bail!("zone 0 is reserved");
        }
        self.host_settings().await.context("host settings")?;
        let table = TABLE_BASE + u32::from(d.zone);
        let (vrf_name, tx_name) = (vrf_name(d.id), tx_name(d.id));
        // A VRF's table cannot change: a domain whose zone changed gets a new VRF.
        if let Some(l) = self.host.link(&vrf_name).await?
            && l.vrf_table != Some(table)
        {
            self.remove_vrf(&l).await?;
        }
        let vrf = self.host.ensure_link(&vrf_name, InfoKind::Vrf, LinkVrf::new(&vrf_name, table).build()).await?;
        self.host.adjust_link(&vrf, None, None, None).await?;
        // Decapsulated packets of at most MTU re-enter through atl-tx, and host
        // sockets sending through it must see the container MTU.
        let tx = self.host.ensure_link(&tx_name, InfoKind::Dummy, LinkDummy::new(&tx_name).build()).await?;
        self.host.adjust_link(&tx, Some(MTU), Some(HOST_MAC), Some(vrf.index)).await?;
        self.ensure_dns(vrf.index, table).await.with_context(|| format!("DNS addresses on {vrf_name}"))?;
        // The IPv4 reverse path filter looks up the way back to a client of a
        // public port in this table and without a mark.
        let confined = d.public && !d.egress;
        if confined {
            self.confine(d.zone, table, true).await?;
        }
        for family in FAMILIES {
            let unreachable =
                route(default_net(family), table).kind(RouteType::Unreachable).priority(UNREACHABLE_METRIC).build();
            self.host.set_route(unreachable).await.with_context(|| format!("unreachable default in table {table}"))?;
            let mut mark = rule(family, table, MARK_RULE_PRIORITY);
            mark.attributes.extend([RuleAttribute::FwMark(d.zone.into()), RuleAttribute::FwMask(0xffff)]);
            self.host.add_rule(mark).await?;
            let on = d.egress || (confined && family == AddressFamily::Inet);
            self.set_egress(table, family, on).await.with_context(|| format!("egress in table {table}"))?;
        }
        if !confined {
            self.confine(d.zone, table, false).await?;
        }
        Ok(Links { vrf: vrf.index, tx: tx.index })
    }

    /// Keeps the marked IPv4 packets of a domain, which all those of containers
    /// are, from the default routes of its table.
    async fn confine(&self, zone: u16, table: u32, on: bool) -> Result<()> {
        let [mut inside, mut outside] = CONFINE_RULE_PRIORITIES.map(|p| rule(AddressFamily::Inet, table, p));
        for r in [&mut inside, &mut outside] {
            r.attributes.extend([RuleAttribute::FwMark(zone.into()), RuleAttribute::FwMask(0xffff)]);
        }
        inside.attributes.push(RuleAttribute::SuppressPrefixLen(0));
        outside.header.action = RuleAction::Unreachable;
        for r in [inside, outside] {
            if on { self.host.add_rule(r).await? } else { self.host.delete_rule(r).await? }
        }
        Ok(())
    }

    /// Puts the DNS addresses on a VRF device. The kernel drops the local route
    /// of an IPv6 address on a VRF when the address is replaced, as agents
    /// before 2.0 did, so an address without its route is added again.
    async fn ensure_dns(&self, vrf: u32, table: u32) -> Result<()> {
        let routes = self.host.routes(AddressFamily::Unspec, table).await?;
        for addr in [DNS4.into(), DNS6.into()] {
            if !routes.iter().any(|r| r.header.kind == RouteType::Local && destination(r) == Some(IpNet::from(addr))) {
                self.host.delete_address(vrf, addr).await?;
                self.host.add_address(vrf, addr).await?;
            }
        }
        Ok(())
    }

    /// Enables forwarding, lets host sockets not bound to a VRF accept
    /// connections from every VRF (the DNS server), moves the local table rule
    /// after the l3mdev rule, and sends answers of public ports by the host's
    /// routes. Interfaces accepting router advertisements
    /// keep accepting them with forwarding on, so the host keeps its SLAAC
    /// default route.
    async fn host_settings(&self) -> Result<()> {
        for interface in fs::read_dir("/proc/sys/net/ipv6/conf")? {
            let accept_ra = interface?.path().join("accept_ra");
            if fs::read_to_string(&accept_ra).is_ok_and(|v| v.trim() == "1") {
                fs::write(&accept_ra, "2").with_context(|| accept_ra.display().to_string())?;
            }
        }
        for name in ["ipv4/ip_forward", "ipv6/conf/all/forwarding", "ipv4/tcp_l3mdev_accept", "ipv4/udp_l3mdev_accept"]
        {
            sysctl(name, "1")?;
        }
        for family in FAMILIES {
            self.host.add_rule(rule(family, TABLE_LOCAL, LOCAL_RULE_PRIORITY)).await?;
            self.host.delete_rule(rule(family, TABLE_LOCAL, 0)).await.context("local rule at 0")?;
            let mut public = rule(family, TABLE_MAIN, MARK_RULE_PRIORITY);
            public.attributes.extend([RuleAttribute::FwMark(PUBLIC_MARK), RuleAttribute::FwMask(u32::MAX)]);
            self.host.add_rule(public).await?;
        }
        Ok(())
    }

    /// Makes the unicast default routes of a table copies of the main table's,
    /// or removes them.
    async fn set_egress(&self, table: u32, family: AddressFamily, on: bool) -> Result<()> {
        let is_default =
            |r: &RouteMessage| r.header.destination_prefix_length == 0 && r.header.kind == RouteType::Unicast;
        let mut want = Vec::new();
        if on {
            want = self.host.routes(family, TABLE_MAIN).await?;
            want.retain(is_default);
        }
        for r in self.host.routes(family, table).await? {
            if is_default(&r) && !want.iter().any(|w| priority(w) == priority(&r)) {
                self.host.delete_route(r).await?;
            }
        }
        for r in want {
            self.host.set_route(egress_copy(r, table)).await?;
        }
        Ok(())
    }

    /// Sets the remote prefixes of a domain: routes to its atl-tx device, whose
    /// to_remote program finds the node hosting each destination. Prefixes not
    /// listed are removed. More specific routes of local containers win.
    pub async fn set_remote(&self, domain: u32, prefixes: &[IpNet]) -> Result<()> {
        let (_, table) = self.vrf(domain).await?;
        let tx = self.host.link(&tx_name(domain)).await?.with_context(|| format!("no link {}", tx_name(domain)))?;
        let mut want: HashSet<IpNet> = prefixes.iter().map(IpNet::trunc).collect();
        for r in self.host.routes(AddressFamily::Unspec, table).await? {
            // The kernel's own routes on atl-tx (IPv6 link-local, multicast) are not ours.
            let ours =
                r.header.protocol == RouteProtocol::Static && r.attributes.contains(&RouteAttribute::Oif(tx.index));
            if ours && !destination(&r).is_some_and(|p| want.remove(&p)) {
                self.host.delete_route(r).await?;
            }
        }
        for p in want {
            let r = route(p, table).output_interface(tx.index).scope(RouteScope::Link).protocol(RouteProtocol::Static);
            self.host.set_route(r.build()).await.with_context(|| format!("route {p} in table {table}"))?;
        }
        Ok(())
    }

    /// Deletes a routing domain; deleting a missing one is fine.
    pub async fn remove_domain(&self, id: u32) -> Result<()> {
        if let Some(vrf) = self.host.link(&vrf_name(id)).await? {
            self.remove_vrf(&vrf).await?;
        }
        self.host.delete_link(&tx_name(id)).await
    }

    /// Deletes a VRF device with the routes and rules of its table.
    async fn remove_vrf(&self, vrf: &Link) -> Result<()> {
        self.host.delete_link(&vrf.name).await?;
        let Some(table) = vrf.vrf_table else { return Ok(()) };
        for r in self.host.routes(AddressFamily::Unspec, table).await? {
            self.host.delete_route(r).await?;
        }
        for family in FAMILIES {
            for r in self.host.rules(family).await? {
                if rtnl::rule_table(&r) == table {
                    self.host.delete_rule(r).await?;
                }
            }
        }
        Ok(())
    }

    /// Creates or updates the interface of a container and returns the index
    /// of its host veth. The domain must exist.
    pub async fn add_container(&self, c: &Container) -> Result<u32> {
        if c.ipv6.to_ipv4_mapped().is_some() {
            bail!("container {} needs an IPv6 address, not {}", c.host_name, c.ipv6);
        }
        let (vrf, table) = self.vrf(c.domain).await?;
        let name = &c.host_name;
        let (connection, inside) = in_netns(&c.netns, Rtnl::connect).await?;
        let mut host = self.host.link(name).await?;
        let mac = mac(c.ipv4);
        // Drives the netlink socket in the container's namespace meanwhile.
        tokio::select! {
            result = async {
                // A host veth whose peer is not eth0 of this namespace (the
                // namespace was replaced) is created again.
                if let Some(h) = &host && inside.link("eth0").await?.and_then(|l| l.peer) != Some(h.index) {
                    self.host.delete_link(name).await?;
                    host = None;
                }
                let add_addresses = host.is_none() || !c.own_stack;
                let host = match host {
                    Some(h) => h,
                    None => {
                        let netns = fs::File::open(&c.netns)?;
                        self.host.ensure_link(name, InfoKind::Veth, veth(name, mac, &netns)).await?
                    }
                };
                self.host.adjust_link(&host, Some(MTU), Some(HOST_MAC), Some(vrf.index)).await?;
                configure_container(&inside, c, mac, add_addresses).await.with_context(|| format!("container side of {name}"))?;
                anyhow::Ok(host.index)
            } => {
                let index = result?;
                for addr in [IpAddr::V4(c.ipv4), c.ipv6.into()] {
                    let r = route(addr.into(), table).output_interface(index).scope(RouteScope::Link).build();
                    self.host.set_route(r).await.with_context(|| format!("route to {addr}"))?;
                    self.host.set_neighbour(index, addr, mac).await?;
                }
                Ok(index)
            }
            () = connection => bail!("netlink socket in {} closed", c.netns.display()),
        }
    }

    /// Deletes the interface of a container; deleting a missing one is fine.
    pub async fn remove_container(&self, host_name: &str) -> Result<()> {
        self.host.delete_link(host_name).await
    }

    /// Lists the routing domains and host veths on the node, so the agent can
    /// recover the zones and remove what it no longer knows after a restart.
    pub async fn list(&self) -> Result<Inventory> {
        let mut out = Inventory::default();
        for l in self.host.links().await? {
            if l.kind == Some(InfoKind::Veth) {
                if l.name.starts_with("atl") {
                    out.veths.push(l.name);
                }
                continue;
            }
            let id = l.name.strip_prefix("atl-vrf").or_else(|| l.name.strip_prefix("atl-tx"));
            let Some(id) = id.and_then(|id| id.parse().ok()) else { continue };
            let zone = out.zones.entry(id).or_default();
            if let Some(table) = l.vrf_table {
                *zone = table.checked_sub(TABLE_BASE).and_then(|z| u16::try_from(z).ok());
            }
        }
        Ok(out)
    }

    /// The VRF device of a domain and its table.
    async fn vrf(&self, domain: u32) -> Result<(Link, u32)> {
        let name = vrf_name(domain);
        let vrf = self.host.link(&name).await?.with_context(|| format!("no link {name}"))?;
        let table = vrf.vrf_table.with_context(|| format!("{name} is not a VRF"))?;
        Ok((vrf, table))
    }
}

/// The veth pair of a container. The peer gets its final attributes in its own
/// namespace right away.
fn veth(name: &str, mac: [u8; 6], netns: &fs::File) -> LinkMessage {
    let peer = LinkUnspec::new_with_name("eth0").mtu(MTU).address(mac.into()).setns_by_fd(netns.as_raw_fd()).build();
    LinkVeth::new(name, "eth0")
        .set_info_data(InfoData::Veth(InfoVeth::Peer(peer)))
        .mtu(MTU)
        .address(HOST_MAC.into())
        .build()
}

/// Sets up the container side through a socket in its network namespace.
async fn configure_container(inside: &Rtnl, c: &Container, mac: [u8; 6], add_addresses: bool) -> Result<()> {
    in_netns(&c.netns, || {
        sysctl("ipv6/conf/eth0/accept_ra", "0")?;
        sysctl("ipv6/conf/eth0/autoconf", "0")
    })
    .await?;
    let lo = inside.link("lo").await?.context("no link lo")?;
    inside.adjust_link(&lo, None, None, None).await?;
    let eth0 = inside.link("eth0").await?.context("no link eth0")?;
    inside.adjust_link(&eth0, Some(MTU), Some(mac), None).await?;
    if add_addresses {
        for addr in [IpAddr::V4(c.ipv4), c.ipv6.into()] {
            inside.add_address(eth0.index, addr).await.with_context(|| format!("address {addr}"))?;
        }
    }
    for (gateway, family) in GATEWAYS.into_iter().zip(FAMILIES) {
        inside.set_neighbour(eth0.index, gateway, HOST_MAC).await?;
        let r = route(default_net(family), TABLE_MAIN).output_interface(eth0.index).gateway(gateway)?.onlink().build();
        inside.set_route(r).await.with_context(|| format!("default route via {gateway}"))?;
    }
    Ok(())
}

fn sysctl(name: &str, value: &str) -> Result<()> {
    fs::write(Path::new("/proc/sys/net").join(name), value).with_context(|| format!("sysctl {name}"))
}

fn default_net(family: AddressFamily) -> IpNet {
    if family == AddressFamily::Inet6 { ipnet::Ipv6Net::default().into() } else { ipnet::Ipv4Net::default().into() }
}

fn route(net: IpNet, table: u32) -> RouteMessageBuilder<IpAddr> {
    RouteMessageBuilder::<IpAddr>::new()
        .destination_prefix(net.addr(), net.prefix_len())
        .expect("the length of an IpNet fits its family")
        .table_id(table)
        .protocol(RouteProtocol::Boot)
}

/// A default route of the main table for `table`: without the preferred
/// source, which is no address of the VRF, and without state flags the kernel
/// refuses on input.
fn egress_copy(r: RouteMessage, table: u32) -> RouteMessage {
    let mut copy = route(default_net(r.header.address_family), table).build();
    copy.header.flags = r.header.flags & RouteFlags::Onlink;
    copy.attributes.extend(r.attributes.into_iter().filter_map(|a| match a {
        RouteAttribute::Gateway(_) | RouteAttribute::Via(_) | RouteAttribute::Oif(_) | RouteAttribute::Priority(_) => {
            Some(a)
        }
        RouteAttribute::MultiPath(mut hops) => {
            for hop in &mut hops {
                hop.flags &= RouteNextHopFlags::Onlink;
            }
            Some(RouteAttribute::MultiPath(hops))
        }
        _ => None,
    }));
    copy
}

fn priority(r: &RouteMessage) -> u32 {
    r.attributes.iter().find_map(|a| if let RouteAttribute::Priority(p) = a { Some(*p) } else { None }).unwrap_or(0)
}

fn destination(r: &RouteMessage) -> Option<IpNet> {
    let addr = r.attributes.iter().find_map(|a| match a {
        RouteAttribute::Destination(RouteAddress::Inet(a)) => Some(IpAddr::V4(*a)),
        RouteAttribute::Destination(RouteAddress::Inet6(a)) => Some(IpAddr::V6(*a)),
        _ => None,
    });
    let addr = addr.or(match r.header.address_family {
        AddressFamily::Inet => Some(Ipv4Addr::UNSPECIFIED.into()),
        AddressFamily::Inet6 => Some(Ipv6Addr::UNSPECIFIED.into()),
        _ => None,
    })?;
    IpNet::new(addr, r.header.destination_prefix_length).ok()
}

fn rule(family: AddressFamily, table: u32, priority: u32) -> RuleMessage {
    let mut r = RuleMessage::default();
    r.header.family = family;
    r.header.action = RuleAction::ToTable;
    r.attributes = vec![RuleAttribute::Table(table), RuleAttribute::Priority(priority)];
    r
}
