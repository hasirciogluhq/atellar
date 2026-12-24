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
//! NetworkPolicy is enforced in the forward hook for new connections of the
//! Default domain that come from a local container; decapsulated packets were
//! checked at their source node. Traffic to the node (DNS) and from it
//! (probes, ingress tunnels) is never filtered, like Kubernetes allows
//! connections between a pod and its node.
#![cfg(target_os = "linux")]

mod netlink;
mod policy;
mod ruleset;
mod table;
#[cfg(test)]
mod tests;

use std::net::SocketAddr;

use anyhow::Result;
use atellar_api::v1;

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

/// The whole content of the table.
#[derive(Clone, Debug, Default)]
pub struct State<'a> {
    pub zones: Vec<Zone>,
    pub services: Vec<Service>,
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

/// Removes the table; removing a missing one is fine.
pub fn delete() -> Result<()> {
    table::Table::reset().delete().commit()
}
