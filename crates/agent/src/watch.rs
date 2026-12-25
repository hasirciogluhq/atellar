//! What others change in the node's network, as the kernel tells it, and how
//! often the agent sets it right.

use std::io::ErrorKind;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result};
use ipnet::IpNet;
use netlink_sys::Socket;
use netlink_sys::protocols::{NETLINK_NETFILTER, NETLINK_ROUTE};
use nix::libc;
use nix::net::if_::if_indextoname;
use nix::sys::socket::{setsockopt, sockopt::RcvBufForce};
use rtnetlink::packet_core::{NetlinkMessage, NetlinkPayload};
use rtnetlink::packet_route::RouteNetlinkMessage;
use rtnetlink::packet_route::link::{LinkAttribute, LinkFlags, LinkMessage};
use rtnetlink::packet_route::route::{RouteAttribute, RouteHeader};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::time::Instant;

use crate::node::addresses;

/// What the names of the node's interfaces start with.
const PREFIX: &str = "atl";
const BUFFER: usize = 1 << 20;
/// Every nftables message about an object starts, after struct nlmsghdr and
/// struct nfgenmsg, with an attribute (length, type, value) of its table's name.
const NFTABLES_HEADER: usize = 20;
const NFTABLES_TABLE: &[u8] = b"\x01\0atellar\0";

const MIN_PAUSE: Duration = Duration::from_secs(1);
const MAX_PAUSE: Duration = Duration::from_secs(30);
/// The pause is short again after this long without a change.
const QUIET: Duration = Duration::from_secs(60);

/// The kernel's messages about changes in the network namespace of the thread
/// that opened it, the agent's own included.
pub struct Watch {
    route: AsyncFd<Socket>,
    nftables: AsyncFd<Socket>,
    addresses: Mutex<Vec<IpAddr>>,
}

impl Watch {
    pub fn open() -> Result<Self> {
        let groups = [
            libc::RTNLGRP_LINK,
            libc::RTNLGRP_TC,
            libc::RTNLGRP_IPV4_IFADDR,
            libc::RTNLGRP_IPV6_IFADDR,
            libc::RTNLGRP_IPV4_ROUTE,
            libc::RTNLGRP_IPV6_ROUTE,
            libc::RTNLGRP_IPV4_RULE,
            libc::RTNLGRP_IPV6_RULE,
        ];
        Ok(Self {
            route: subscribe(NETLINK_ROUTE, &groups).context("rtnetlink notifications")?,
            nftables: subscribe(NETLINK_NETFILTER, &[libc::NFNLGRP_NFTABLES as u32])
                .context("nftables notifications")?,
            addresses: host_addresses().into(),
        })
    }

    /// Waits until there may be something to read.
    pub async fn readable(&self) -> Result<()> {
        // Cleared before reading, so that what arrives meanwhile counts.
        tokio::select! {
            ready = self.route.readable() => ready?.clear_ready(),
            ready = self.nftables.readable() => ready?.clear_ready(),
        }
        Ok(())
    }

    /// Reads what has arrived; returns what somebody changed that the agent
    /// cares for. Called after its own changes it forgets them.
    pub fn read(&self) -> Option<String> {
        let (mut found, mut asked) = (None, false);
        drain(&self.route, |message| {
            let Ok(message) = NetlinkMessage::<RouteNetlinkMessage>::deserialize(message) else { return };
            let NetlinkPayload::InnerMessage(message) = message.payload else { return };
            asked |= matches!(message, RouteNetlinkMessage::NewAddress(_) | RouteNetlinkMessage::DelAddress(_));
            found = found.take().or_else(|| lost(&message));
        });
        drain(&self.nftables, |message| {
            if message.get(NFTABLES_HEADER + 2..).is_some_and(|attributes| attributes.starts_with(NFTABLES_TABLE)) {
                found.get_or_insert_with(|| "the nftables table".into());
            }
        });
        if asked {
            let new = host_addresses();
            let old = std::mem::replace(&mut *self.addresses.lock().unwrap(), new.clone());
            if old != new {
                found.get_or_insert_with(|| "the addresses of the node".into());
            }
        }
        found
    }
}

fn host_addresses() -> Vec<IpAddr> {
    addresses().iter().map(IpNet::addr).collect()
}

fn subscribe(protocol: isize, groups: &[u32]) -> Result<AsyncFd<Socket>> {
    let mut socket = Socket::new(protocol)?;
    socket.bind_auto()?;
    socket.set_non_blocking(true)?;
    setsockopt(&socket, RcvBufForce, &BUFFER)?;
    for group in groups {
        socket.add_membership(*group)?;
    }
    // SAFETY: the socket keeps its descriptor until it is dropped.
    Ok(unsafe { AsyncFd::register_with_interest(socket, Interest::READABLE) }?)
}

/// Passes every message that has arrived to `each`. Lost ones count as nothing:
/// the network is set right now and then anyway.
fn drain(socket: &AsyncFd<Socket>, mut each: impl FnMut(&[u8])) {
    loop {
        match socket.get_ref().recv_from_full() {
            Ok((datagram, _)) => {
                let mut rest = &datagram[..];
                while let Some(len) = rest.first_chunk().map(|len| u32::from_ne_bytes(*len) as usize) {
                    let Some(message) = rest.get(..len).filter(|m| m.len() >= 16) else { break };
                    each(message);
                    rest = rest.get(len.next_multiple_of(4)..).unwrap_or_default();
                }
            }
            Err(e) if e.raw_os_error() == Some(libc::ENOBUFS) => {}
            Err(e) => {
                if e.kind() != ErrorKind::WouldBlock {
                    tracing::warn!("network notifications: {e}");
                }
                return;
            }
        }
    }
}

/// What the node's network lacks after a change, if it does. The default routes
/// of the host count in both directions: domains with internet egress copy them.
fn lost(message: &RouteNetlinkMessage) -> Option<String> {
    let of_node = |index: u32| if_indextoname(index).ok()?.into_string().ok().filter(|name| name.starts_with(PREFIX));
    match message {
        RouteNetlinkMessage::DelLink(link) => Some(format!("interface {}", link_name(link)?)),
        RouteNetlinkMessage::NewLink(link) if !link.header.flags.contains(LinkFlags::Up) => {
            Some(format!("interface {}, which is down", link_name(link)?))
        }
        RouteNetlinkMessage::DelAddress(address) => Some(format!("an address of {}", of_node(address.header.index)?)),
        RouteNetlinkMessage::DelTrafficFilter(tc) | RouteNetlinkMessage::DelQueueDiscipline(tc) => {
            Some(format!("a filter of {}", of_node(tc.header.index as u32)?))
        }
        RouteNetlinkMessage::DelRule(_) => Some("a routing rule".into()),
        RouteNetlinkMessage::NewRoute(route) | RouteNetlinkMessage::DelRoute(route) => {
            let main = route.header.table == RouteHeader::RT_TABLE_MAIN;
            if main && route.header.destination_prefix_length == 0 {
                return Some("a default route of the host".into());
            }
            let interface = route.attributes.iter().find_map(|a| match a {
                RouteAttribute::Oif(index) => of_node(*index),
                _ => None,
            });
            let deleted = matches!(message, RouteNetlinkMessage::DelRoute(_));
            interface.filter(|_| deleted).map(|name| format!("a route to {name}"))
        }
        _ => None,
    }
}

fn link_name(link: &LinkMessage) -> Option<&str> {
    let name = link.attributes.iter().find_map(|a| match a {
        LinkAttribute::IfName(name) => Some(name.as_str()),
        _ => None,
    });
    name.filter(|name| name.starts_with(PREFIX))
}

/// When to set the network right after somebody changed it: at once, and once
/// more a little later, as whoever changed it may not be done. Somebody who does
/// it again and again gets longer and longer pauses.
#[derive(Default)]
pub struct Repairs {
    due: Option<Instant>,
    last: Option<Instant>,
    pause: Duration,
    changed: bool,
}

impl Repairs {
    pub fn changed(&mut self, now: Instant) {
        self.changed = true;
        let at = self.last.map_or(now, |last| now.max(last + self.pause));
        self.due = Some(self.due.map_or(at, |due| due.min(at)));
    }

    pub fn due(&self) -> Option<Instant> {
        self.due
    }

    pub fn repaired(&mut self, now: Instant) {
        if std::mem::take(&mut self.changed) {
            let quiet = self.last.is_none_or(|last| now - last > QUIET.max(2 * self.pause));
            self.pause = if quiet { MIN_PAUSE } else { (2 * self.pause).clamp(MIN_PAUSE, MAX_PAUSE) };
            self.due = Some(now + self.pause);
            self.last = Some(now);
        } else {
            self.due = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repairs_are_paced() {
        let start = Instant::now();
        // When somebody changes something, and when it is repaired, in seconds.
        for (name, changes, want) in [
            ("once", &[10.0][..], &[10.0, 11.0][..]),
            ("a burst", &[10.0, 10.1, 10.2, 10.9], &[10.0, 11.0, 13.0]),
            ("now and then", &[10.0, 100.0], &[10.0, 11.0, 100.0, 101.0]),
        ] {
            let mut repairs = Repairs::default();
            let mut done = Vec::new();
            for tenth in 0..2000 {
                let now = start + Duration::from_millis(tenth * 100);
                let secs = tenth as f64 / 10.0;
                if changes.contains(&secs) {
                    repairs.changed(now);
                }
                if repairs.due().is_some_and(|due| due <= now) {
                    repairs.repaired(now);
                    done.push(secs);
                }
            }
            assert_eq!(done, want, "{name}");
        }

        let mut repairs = Repairs::default();
        let mut done = 0;
        for tenth in 0..6000 {
            let now = start + Duration::from_millis(tenth * 100);
            repairs.changed(now);
            if repairs.due().is_some_and(|due| due <= now) {
                repairs.repaired(now);
                done += 1;
            }
        }
        assert!((20..=30).contains(&done), "{done} repairs in ten minutes of a fight");
    }
}
