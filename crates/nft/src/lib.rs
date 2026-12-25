//! The one nftables table of Atellar, inet atellar: conntrack zones, internet
//! egress NAT, the Service DNAT fallback, NetworkPolicy and the filter for the
//! encapsulation port. [`apply`] rebuilds the table in one atomic transaction.
//!
//! Zones. Packets of a routing domain carry its zone in the low 16 bits of
//! skb->mark (from_container, from_backbone, SO_MARK); raw prerouting turns it
//! into the conntrack zone before conntrack sees the packet, so overlapping
//! addresses of different domains never share an entry. Host sockets sending
//! into a VRF get the zone of that VRF in raw output.
//!
//! Internet egress. Replies from the internet arrive on the uplink without a
//! mark, so conntrack looks them up in zone 0 and could never find a
//! connection tracked in its domain's zone. Connections leaving the domain to
//! the uplink therefore get the zone on their original direction only (a
//! directional zone): their reply tuples live in zone 0, where masquerade keeps
//! them unique even when two domains use the same source address and port.
//! Everything else (traffic inside the domain, the DNS address, Services) keeps
//! the zone in both directions. Masquerade stores the zone in the ct mark, and
//! replies get it back as skb mark, which selects the domain's table through
//! the fwmark rule of the endpoint crate.
//!
//! Grants (AccessGrant) are the only way from one domain into another. Their
//! connections use directional zones, too: the Default domain on the original
//! direction, zone 0 on the reply, where SNAT to the grant address keeps equal
//! targets of two domains apart. See `ruleset::grants`.
//!
//! Public ports lead from the node's addresses to a container, whatever its
//! domain, and keep the client's address. See `ruleset::public`.
//!
//! NetworkPolicy is enforced in the forward hook for new connections of the
//! Default domain that come from a local container; decapsulated packets were
//! checked at their source node. It does not apply between a container and its
//! node: containers reach only the DNS server there, and the node (probes,
//! ingress tunnels) reaches every container.
#![cfg(target_os = "linux")]

mod conntrack;
mod netlink;
mod policy;
mod ruleset;
mod table;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::ops::RangeInclusive;

use anyhow::Result;
use atellar_api::v1;
use atellar_datapath_abi::PUBLIC_MARK;

/// A routing domain present on the node.
#[derive(Clone, Debug)]
pub struct Zone {
    pub zone: u16,
    /// The domain's VRF device.
    pub vrf: String,
    /// Masquerade traffic leaving the domain to the uplink.
    pub egress: bool,
}

/// A vip Service address whose packets get DNAT when they still carry it
/// (runtimes the socket load balancer cannot see: gVisor, microVMs, raw
/// sockets).
#[derive(Clone, Debug)]
pub struct Service {
    pub zone: u16,
    /// IPPROTO_TCP or IPPROTO_UDP.
    pub proto: u8,
    pub addr: SocketAddr,
    /// Ready backends, same family as `addr`; none drops the packets.
    pub backends: Vec<SocketAddr>,
}

impl Service {
    fn is_ipv6(&self) -> bool {
        self.addr.ip().to_canonical().is_ipv6()
    }
}

/// Lets addresses of the Default domain reach a Service of another domain on
/// this node.
#[derive(Clone, Debug)]
pub struct Grant {
    /// `addr` belongs to the Default domain, `zone` and `backends` to the target
    /// domain. An address leads to one domain only.
    pub service: Service,
    pub sources: Vec<IpAddr>,
}

/// Public ports of a container of this node. Those of all containers must not
/// overlap.
#[derive(Clone, Debug, PartialEq)]
pub struct PublicPort {
    /// The domain of the container.
    pub zone: u16,
    pub addr: IpAddr,
    /// IPPROTO_TCP or IPPROTO_UDP.
    pub proto: u8,
    pub ports: RangeInclusive<u16>,
    /// The port of the container that the first one leads to. Only a single
    /// port may differ from it.
    pub target: u16,
}

/// The whole content of the table.
#[derive(Clone, Debug, Default)]
pub struct State<'a> {
    pub zones: Vec<Zone>,
    pub services: Vec<Service>,
    pub grants: Vec<Grant>,
    pub public: Vec<PublicPort>,
    /// The addresses of this node that public ports are open on.
    pub addresses: Vec<IpAddr>,
    /// Zone of the Default domain; `None` when it is not on this node.
    pub default_zone: Option<u16>,
    /// NetworkPolicy of the Default domain; `None` allows everything.
    pub policy: Option<&'a v1::PolicySet>,
    /// Interfaces allowed to deliver encapsulated packets (UDP 7472):
    /// WireGuard and trusted underlay interfaces.
    pub backbone: Vec<String>,
}

/// Replaces the content of the table with `state` in one transaction, in the
/// network namespace of the calling thread.
pub fn apply(state: &State) -> Result<()> {
    ruleset::build(state)?.commit()
}

/// Ends the connections to public ports whose container is not one of `servers`,
/// given by zone and address. Without this, datagrams of a known client would go
/// on to an address nobody has any more.
pub fn end_others(servers: &HashSet<(u16, IpAddr)>) -> Result<()> {
    conntrack::delete(PUBLIC_MARK, |mark, server| !servers.contains(&(mark as u16, server)))
}

/// Removes the table; removing a missing one is fine.
pub fn delete() -> Result<()> {
    table::Table::reset().delete().commit()
}
