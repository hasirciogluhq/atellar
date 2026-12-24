//! `from_container`: host veth ingress, i.e. everything a container sends.

use core::arch::asm;

use atellar_datapath_abi::{Endpoint, FlowKey, FlowKind, FlowState, Mac, Reason};
use aya_ebpf::{
    bindings::{BPF_ANY, TC_ACT_OK},
    macros::classifier,
    programs::TcContext,
};

use crate::{
    flow::{Drop, emit, finish, now, parse_ip, raw},
    maps::{ENDPOINTS_LOCAL, FLOW_STATES, NS_VRF},
    packet::{ETH_LEN, ETH_P_ARP, ETH_P_IP, ETH_P_IPV6, IPPROTO_ICMPV6, IPPROTO_TCP, IPPROTO_UDP},
};

const NSEC_PER_SEC: u64 = 1_000_000_000;
const FLOW_REPORT_NS: u64 = 10 * NSEC_PER_SEC;
/// The least bucket depth: two 64 KB GSO packets.
const BUCKET_MIN: u64 = 2 * 65536;

const DHCP_SERVER: u16 = 67_u16.to_be();
const DHCPV6_SERVER: u16 = 547_u16.to_be();
const ICMP6_ROUTER_ADVERT: u8 = 134;
const ICMP6_NEIGHBOR_ADVERT: u8 = 136;
const ICMP6_REDIRECT: u8 = 137;
const TCP_FIN: u8 = 0x01;
const TCP_SYN: u8 = 0x02;
const TCP_RST: u8 = 0x04;

const ARP_LEN: usize = 8;
const ICMP6_LEN: usize = 8;

/// The part of the Ethernet header that is checked.
#[repr(C)]
struct Source {
    mac: Mac,
    proto: u16,
}

/// The sender of an ARP packet.
#[repr(C)]
struct ArpSender {
    mac: Mac,
    ipv4: [u16; 2],
}

#[classifier]
pub fn from_container(ctx: TcContext) -> i32 {
    let mut k = FlowKey { ifindex: unsafe { (*raw(&ctx)).ifindex }, ..Default::default() };
    let result = filter(&ctx, &mut k);
    finish(&ctx, &k, result)
}

#[inline(always)]
fn filter(ctx: &TcContext, k: &mut FlowKey) -> Result<i32, Drop> {
    let ep_ptr = ENDPOINTS_LOCAL.get_ptr_mut(&k.ifindex).ok_or(Drop(Reason::NO_ENDPOINT, 0))?;
    let ep = unsafe { &*ep_ptr };
    let ns = ep.namespace_id;
    let src: Source = ctx.load(size_of::<Mac>()).map_err(|_| Drop(Reason::INVALID, ns))?;
    if src.mac != ep.mac {
        return Err(Drop(Reason::SPOOF, ns));
    }

    let v6 = match src.proto {
        ETH_P_ARP => {
            // Only the container's own sender MAC and IPv4 address.
            let sender: ArpSender = ctx.load(ETH_LEN + ARP_LEN).map_err(|_| Drop(Reason::INVALID, ns))?;
            let [a, b] = sender.ipv4.map(u16::to_ne_bytes);
            if sender.mac != ep.mac || u32::from_ne_bytes([a[0], a[1], b[0], b[1]]) != ep.ipv4 {
                return Err(Drop(Reason::SPOOF, ns));
            }
            return Ok(TC_ACT_OK);
        }
        ETH_P_IP => false,
        ETH_P_IPV6 => true,
        _ => return Err(Drop(Reason::INVALID, ns)),
    };

    let l4 = parse_ip(ctx, ETH_LEN, v6, k).map_err(|_| Drop(Reason::INVALID, ns))?;
    let from_server = |port| k.proto == IPPROTO_UDP && k.sport == port;
    if !v6 {
        if k.saddr.0[3] != ep.ipv4 {
            return Err(Drop(Reason::SPOOF, ns));
        }
        if from_server(DHCP_SERVER) {
            return Err(Drop(Reason::DHCP, ns));
        }
    } else {
        // The link-local address is only for NDP.
        if k.saddr != ep.ipv6 && !(k.proto == IPPROTO_ICMPV6 && k.saddr == ep.mac.link_local()) {
            return Err(Drop(Reason::SPOOF, ns));
        }
        if k.proto == IPPROTO_ICMPV6
            && let Some(l4) = l4
            && !icmp6_allowed(ctx, l4, ep)
        {
            return Err(Drop(Reason::NDP, ns));
        }
        if from_server(DHCPV6_SERVER) {
            return Err(Drop(Reason::DHCP, ns));
        }
    }

    let vrf = unsafe { NS_VRF.get(&ns) }.ok_or(Drop(Reason::NO_NAMESPACE, ns))?;
    if ep.bandwidth != 0 && !police(ctx, ep_ptr) {
        return Err(Drop(Reason::BANDWIDTH, ns));
    }
    let tcp_flags = match l4 {
        Some(l4) if k.proto == IPPROTO_TCP => ctx.load(l4 + 13).unwrap_or(0),
        _ => 0,
    };
    track(ctx, k, ns, tcp_flags);
    ctx.set_mark(vrf.zone.into());
    Ok(TC_ACT_OK)
}

/// Rejects router advertisements, redirects and neighbor advertisements for
/// addresses the container does not own.
#[inline(always)]
fn icmp6_allowed(ctx: &TcContext, l4: usize, ep: &Endpoint) -> bool {
    let Ok([kind, ..]) = ctx.load::<[u8; ICMP6_LEN]>(l4) else { return false };
    match kind {
        ICMP6_ROUTER_ADVERT | ICMP6_REDIRECT => false,
        ICMP6_NEIGHBOR_ADVERT => {
            ctx.load(l4 + ICMP6_LEN).is_ok_and(|target| ep.ipv6 == target || ep.mac.link_local() == target)
        }
        _ => true,
    }
}

/// A token bucket per container, 100 ms of its rate deep. Races between CPUs
/// only make it slightly inexact.
#[inline(always)]
fn police(ctx: &TcContext, ep: *mut Endpoint) -> bool {
    let now = now();
    // Raw accesses: other CPUs write the bucket at the same time.
    let Endpoint { bandwidth, tokens, t_last, .. } = unsafe { ep.read() };
    let elapsed = now.wrapping_sub(t_last);
    let depth = (bandwidth / 10).max(BUCKET_MIN);
    // After a second of silence, or on the first packet, the bucket is full; the
    // cap also keeps the multiplication from overflowing.
    let tokens = if elapsed > NSEC_PER_SEC { depth } else { (tokens + elapsed * bandwidth / NSEC_PER_SEC).min(depth) };
    let left = tokens.checked_sub(ctx.len().into());
    unsafe {
        (*ep).t_last = now;
        (*ep).tokens = left.unwrap_or(tokens);
    }
    left.is_some()
}

/// Keeps per-flow totals and emits start, periodic update and end records.
#[inline(always)]
fn track(ctx: &TcContext, k: &FlowKey, namespace_id: u32, tcp_flags: u8) {
    let now = now();
    let packets = u64::from(unsafe { (*raw(ctx)).gso_segs }).max(1);
    let len = u64::from(ctx.len());
    let f = match FLOW_STATES.get_ptr_mut(k) {
        Some(f) if unsafe { (*f).closed } == 0 || tcp_flags & TCP_SYN == 0 => f,
        _ => {
            let new = FlowState { start: now, reported: now, packets, bytes: len, ..Default::default() };
            // A failed insert only loses the totals of this flow.
            let _ = FLOW_STATES.insert(k, &new, BPF_ANY.into());
            return emit(FlowKind::START, Reason::NONE, k, namespace_id, now, now, packets, len);
        }
    };
    let kind = unsafe {
        add(&raw mut (*f).packets, packets);
        add(&raw mut (*f).bytes, len);
        if (*f).closed != 0 {
            return;
        }
        if tcp_flags & (TCP_FIN | TCP_RST) != 0 {
            (*f).closed = 1;
            FlowKind::END
        } else if now.wrapping_sub((*f).reported) >= FLOW_REPORT_NS {
            (*f).reported = now;
            FlowKind::UPDATE
        } else {
            return;
        }
    };
    let f = unsafe { &*f };
    emit(kind, Reason::NONE, k, namespace_id, now, f.start, f.packets, f.bytes);
}

/// Adds atomically. `core` offers atomics from cpu v4 on only; this instruction
/// exists on every kernel.
#[inline(always)]
unsafe fn add(to: *mut u64, n: u64) {
    unsafe { asm!("lock *(u64 *)({to} + 0) += {n}", to = in(reg) to, n = in(reg) n, options(nostack)) }
}
