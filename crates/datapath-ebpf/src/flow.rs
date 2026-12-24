//! Packet parsing into flow keys and flow record emission.

use atellar_datapath_abi::{Addr, FlowKey, FlowKind, FlowRecord, Reason};
use aya_ebpf::{
    EbpfContext as _,
    bindings::{__sk_buff, TC_ACT_SHOT},
    cty::c_long,
    helpers::bpf_ktime_get_ns,
    programs::TcContext,
};

use crate::{
    maps::FLOWS,
    packet::{IPPROTO_TCP, IPPROTO_UDP, IPV6_LEN, Ipv4, Ipv6},
};

const IPV6_EXT_MAX: usize = 4;
const IPPROTO_HOPOPTS: u8 = 0;
const IPPROTO_ROUTING: u8 = 43;
const IPPROTO_FRAGMENT: u8 = 44;
const IPPROTO_DSTOPTS: u8 = 60;

/// The end of a program that drops its packet: why, and the namespace it
/// belonged to (0 when unknown).
pub struct Drop(pub Reason, pub u32);

/// Finishes a program: returns its action, or reports the drop of the flow `k`.
#[inline(always)]
pub fn finish(ctx: &TcContext, k: &FlowKey, result: Result<i32, Drop>) -> i32 {
    match result {
        Ok(action) => action,
        Err(Drop(reason, namespace_id)) => {
            let now = now();
            emit(FlowKind::DROP, reason, k, namespace_id, now, now, 1, ctx.len().into());
            TC_ACT_SHOT
        }
    }
}

#[inline(always)]
pub fn now() -> u64 {
    unsafe { bpf_ktime_get_ns() }
}

/// The fields of the context that `TcContext` has no accessor for.
#[inline(always)]
pub fn raw(ctx: &TcContext) -> *mut __sk_buff {
    ctx.as_ptr().cast()
}

/// Fills the addresses, protocol and ports of `k` from the IP packet at `off`.
/// Returns the offset of the L4 header, `None` for a non-first fragment, which
/// has no L4 header, and an error for a malformed packet. IPv6 extension headers
/// are skipped so they cannot hide an ICMPv6 message.
#[inline(always)]
pub fn parse_ip(ctx: &TcContext, mut off: usize, v6: bool, k: &mut FlowKey) -> Result<Option<usize>, c_long> {
    if v6 {
        let ip: Ipv6 = ctx.load(off)?;
        if ip.version_flow[0] >> 4 != 6 {
            return Err(-1);
        }
        k.saddr = ip.saddr;
        k.daddr = ip.daddr;
        k.proto = ip.nexthdr;
        off += IPV6_LEN;
        for _ in 0..IPV6_EXT_MAX {
            match k.proto {
                IPPROTO_HOPOPTS | IPPROTO_ROUTING | IPPROTO_DSTOPTS => {
                    let [next, len]: [u8; 2] = ctx.load(off)?;
                    k.proto = next;
                    off += (usize::from(len) + 1) * 8;
                }
                IPPROTO_FRAGMENT => {
                    let [next_reserved, frag_off, _, _]: [u16; 4] = ctx.load(off)?;
                    k.proto = next_reserved.to_ne_bytes()[0];
                    off += 8;
                    if frag_off & 0xfff8_u16.to_be() != 0 {
                        return Ok(None);
                    }
                }
                _ => break,
            }
        }
    } else {
        let ip: Ipv4 = ctx.load(off)?;
        let ihl = ip.version_ihl & 0x0f;
        if ip.version_ihl >> 4 != 4 || ihl < 5 {
            return Err(-1);
        }
        k.saddr = Addr::v4(ip.saddr);
        k.daddr = Addr::v4(ip.daddr);
        k.proto = ip.protocol;
        if ip.frag_off & 0x1fff_u16.to_be() != 0 {
            return Ok(None);
        }
        off += usize::from(ihl) * 4;
    }
    if k.proto == IPPROTO_TCP || k.proto == IPPROTO_UDP {
        [k.sport, k.dport] = ctx.load(off)?;
    }
    Ok(Some(off))
}

#[inline(always)]
#[expect(clippy::too_many_arguments, reason = "the fields of the record")]
pub fn emit(
    kind: FlowKind,
    reason: Reason,
    k: &FlowKey,
    namespace_id: u32,
    time: u64,
    start: u64,
    packets: u64,
    bytes: u64,
) {
    // A full ring buffer loses the record, not the packet.
    let Some(mut entry) = FLOWS.reserve(0) else { return };
    entry.write(FlowRecord {
        time,
        start,
        packets,
        bytes,
        ifindex: k.ifindex,
        namespace_id,
        saddr: k.saddr,
        daddr: k.daddr,
        sport: k.sport,
        dport: k.dport,
        proto: k.proto,
        kind,
        reason,
        _pad: 0,
    });
    entry.submit(0);
}
