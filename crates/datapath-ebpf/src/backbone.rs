//! `to_remote` (atl-tx egress) encapsulates traffic for other nodes;
//! `from_underlay` and `from_wireguard` (backbone ingress) decapsulate it.

use atellar_datapath_abi::{
    Addr, ENCAP_FLAG_INNER_V6, ENCAP_MAGIC, ENCAP_PORT, ENCAP_VERSION, FlowKey, HOST_MAC, Mac, NS_STACK, Path, Reason,
    RemoteKey,
};
use aya_ebpf::{
    Global,
    bindings::{
        BPF_F_ADJ_ROOM_ENCAP_L3_IPV4, BPF_F_ADJ_ROOM_ENCAP_L4_UDP, BPF_F_ADJ_ROOM_FIXED_GSO, BPF_F_INGRESS,
        BPF_FIB_LKUP_RET_NO_NEIGH, BPF_FIB_LKUP_RET_SUCCESS, TC_ACT_OK, bpf_adj_room_mode::BPF_ADJ_ROOM_MAC,
        bpf_fib_lookup, bpf_redir_neigh,
    },
    btf_maps::lpm_trie::Key,
    helpers,
    macros::classifier,
    programs::TcContext,
};

use crate::{
    flow::{Drop, finish, parse_ip, raw},
    maps::{DOMAINS, NODES, NS_VRF, REMOTE},
    packet::{ETH_LEN, ETH_P_IP, ETH_P_IPV6, Encap, Ethernet, IPPROTO_UDP, IPV4_LEN, IPV6_LEN, Ipv4, Outer, Udp},
};

const AF_INET: u8 = 2;
const AF_INET6: u8 = 10;
const LOOPBACK_IFINDEX: u32 = 1;

const OUTER_LEN: usize = size_of::<Outer>();
const IPV6_GROWTH: usize = IPV6_LEN - IPV4_LEN;
const DONT_FRAGMENT: u16 = 0x4000_u16.to_be();
/// More fragments and the fragment offset.
const FRAGMENTED: u16 = 0x3fff_u16.to_be();

/// This node's backbone IP in network order, set at load time.
#[unsafe(no_mangle)]
static BACKBONE_IP: Global<u32> = Global::new(0);

#[classifier]
pub fn to_remote(ctx: TcContext) -> i32 {
    let mut k = FlowKey { ifindex: unsafe { (*raw(&ctx)).ifindex }, ..Default::default() };
    let result = encapsulate(&ctx, &mut k);
    finish(&ctx, &k, result)
}

#[classifier]
pub fn from_underlay(ctx: TcContext) -> i32 {
    from_backbone(ctx, ETH_LEN)
}

#[classifier]
pub fn from_wireguard(ctx: TcContext) -> i32 {
    from_backbone(ctx, 0)
}

/// Handles packets arriving on a backbone device whose frames start with `l2`
/// bytes of link-layer header.
#[inline(always)]
fn from_backbone(ctx: TcContext, l2: usize) -> i32 {
    let mut k = FlowKey { ifindex: unsafe { (*raw(&ctx)).ingress_ifindex }, ..Default::default() };
    let result = decapsulate(&ctx, l2, &mut k);
    finish(&ctx, &k, result)
}

/// The EtherType of the packet, in network order.
#[inline(always)]
fn protocol(ctx: &TcContext) -> u16 {
    unsafe { (*raw(ctx)).protocol as u16 }
}

#[inline(always)]
fn encapsulate(ctx: &TcContext, k: &mut FlowKey) -> Result<i32, Drop> {
    let v6 = match protocol(ctx) {
        ETH_P_IP => false,
        ETH_P_IPV6 => true,
        _ => return Err(Drop(Reason::INVALID, 0)),
    };
    parse_ip(ctx, ETH_LEN, v6, k).map_err(|_| Drop(Reason::INVALID, 0))?;
    let no_route = |ns| Drop(Reason::NO_ROUTE, ns);
    let domain_id = *unsafe { DOMAINS.get(&k.ifindex) }.ok_or(no_route(0))?;
    let key = Key::new(size_of::<RemoteKey>() as u32 * 8, RemoteKey { domain_id, addr: k.daddr });
    let route = REMOTE.get(&key).ok_or(no_route(0))?;
    let ns = route.namespace_id;
    let node = unsafe { NODES.get(&route.node) }.ok_or(no_route(ns))?;
    let invalid = |_| Drop(Reason::INVALID, ns);

    let hash = unsafe { helpers::bpf_get_hash_recalc(raw(ctx)) } as u16;
    // The container MTU leaves room for the outer headers, so GSO segments keep their size.
    let flags = BPF_F_ADJ_ROOM_FIXED_GSO | BPF_F_ADJ_ROOM_ENCAP_L3_IPV4 | BPF_F_ADJ_ROOM_ENCAP_L4_UDP;
    ctx.adjust_room(OUTER_LEN as i32, BPF_ADJ_ROOM_MAC, flags.into()).map_err(invalid)?;

    let len = ctx.len() as u16 - ETH_LEN as u16;
    let mut outer = Outer {
        ip: Ipv4 {
            version_ihl: 0x45,
            tos: 0,
            tot_len: len.to_be(),
            id: 0,
            frag_off: DONT_FRAGMENT,
            ttl: 64,
            protocol: IPPROTO_UDP,
            check: 0,
            saddr: BACKBONE_IP.load(),
            daddr: route.node,
        },
        udp: Udp {
            source: (0x8000 | hash).to_be(),
            dest: ENCAP_PORT.to_be(),
            len: (len - IPV4_LEN as u16).to_be(),
            check: 0,
        },
        encap: Encap {
            magic: ENCAP_MAGIC.to_be(),
            version: ENCAP_VERSION,
            flags: if v6 { ENCAP_FLAG_INNER_V6 } else { 0 },
            namespace_id: ns.to_be(),
        },
    };
    outer.ip.check = checksum(&outer.ip);
    ctx.store(2 * size_of::<Mac>(), &ETH_P_IP, 0).map_err(invalid)?;
    ctx.store(ETH_LEN, &outer, 0).map_err(invalid)?;

    // Main table lookup: atl-tx is a VRF slave and would select the VRF's table,
    // loopback never is one.
    let (ifindex, next_hop) =
        fib_lookup(ctx, LOOPBACK_IFINDEX, false, Addr::v4(outer.ip.saddr), Addr::v4(outer.ip.daddr))
            .ok_or(no_route(ns))?;
    Ok(match node.path {
        Path::UNDERLAY => redirect_neigh(ifindex, next_hop),
        _ => unsafe { helpers::bpf_redirect(ifindex, 0) as i32 },
    })
}

/// Decapsulates Atellar packets and passes everything else.
#[inline(always)]
fn decapsulate(ctx: &TcContext, l2: usize, k: &mut FlowKey) -> Result<i32, Drop> {
    const PASS: Result<i32, Drop> = Ok(TC_ACT_OK);
    if protocol(ctx) != ETH_P_IP {
        return PASS;
    }
    let Ok(outer) = ctx.load::<Outer>(l2) else { return PASS };
    if outer.ip.protocol != IPPROTO_UDP || outer.udp.dest != ENCAP_PORT.to_be() {
        return PASS;
    }
    k.proto = IPPROTO_UDP;
    k.sport = outer.udp.source;
    k.dport = outer.udp.dest;
    k.saddr = Addr::v4(outer.ip.saddr);
    k.daddr = Addr::v4(outer.ip.daddr);
    // Cryptokey routing proves the source on WireGuard; on an underlay only
    // trusted peers are configured to arrive there.
    match unsafe { NODES.get(&outer.ip.saddr) } {
        Some(node) if node.ingress_ifindex == k.ifindex => {}
        _ => return Err(Drop(Reason::SPOOF, 0)),
    }
    if outer.ip.version_ihl & 0x0f != 5
        || outer.ip.frag_off & FRAGMENTED != 0
        || outer.encap.magic != ENCAP_MAGIC.to_be()
        || outer.encap.version != ENCAP_VERSION
    {
        return Err(Drop(Reason::INVALID, 0));
    }
    let ns = u32::from_be(outer.encap.namespace_id);
    let vrf = unsafe { NS_VRF.get(&ns) }.ok_or(Drop(Reason::NO_NAMESPACE, ns))?;
    let invalid = |_| Drop(Reason::INVALID, ns);

    // 5.10 has no BPF_F_ADJ_ROOM_DECAP_L3_IPV6, so skb->protocol is switched by
    // bpf_skb_change_proto, whose 20 inserted bytes are removed with the outer headers.
    let v6 = outer.encap.flags & ENCAP_FLAG_INNER_V6 != 0;
    let proto = if v6 { ETH_P_IPV6 } else { ETH_P_IP };
    let mut surplus = OUTER_LEN;
    if v6 {
        ctx.change_proto(proto, 0).map_err(invalid)?;
        surplus += IPV6_GROWTH;
    }
    ctx.adjust_room(-(surplus as i32), BPF_ADJ_ROOM_MAC, 0).map_err(invalid)?;
    // Both redirects below need an Ethernet header; WireGuard frames have none.
    if l2 == 0 {
        ctx.change_head(ETH_LEN as u32, 0).map_err(invalid)?;
    }
    ctx.store(0, &Ethernet { dst: Mac::new(HOST_MAC), src: Mac::default(), proto }, 0).map_err(invalid)?;
    *k = FlowKey { ifindex: k.ifindex, ..Default::default() };
    parse_ip(ctx, ETH_LEN, v6, k).map_err(invalid)?;

    if vrf.flags & NS_STACK != 0 {
        // Re-enter the stack on the VRF slave so conntrack and policy see the
        // packet; the destination MAC is atl-tx's own.
        ctx.set_mark(vrf.zone.into());
        return Ok(unsafe { helpers::bpf_redirect(vrf.tx_ifindex, BPF_F_INGRESS.into()) as i32 });
    }
    // Private fast path: a lookup from a VRF slave uses the VRF's table.
    let (ifindex, next_hop) =
        fib_lookup(ctx, vrf.tx_ifindex, v6, k.saddr, k.daddr).ok_or(Drop(Reason::NO_ROUTE, ns))?;
    Ok(redirect_neigh(ifindex, next_hop))
}

/// A next hop as the fib and redirect helpers exchange it.
struct NextHop {
    family: u8,
    addr: [u32; 4],
}

/// Routes a packet as if it arrived on `ifindex`. Returns the output device and
/// the next hop.
#[inline(always)]
fn fib_lookup(ctx: &TcContext, ifindex: u32, v6: bool, src: Addr, dst: Addr) -> Option<(u32, NextHop)> {
    let mut fib: bpf_fib_lookup = unsafe { core::mem::zeroed() };
    fib.ifindex = ifindex;
    if v6 {
        fib.family = AF_INET6;
        fib.__bindgen_anon_3.ipv6_src = src.0;
        fib.__bindgen_anon_4.ipv6_dst = dst.0;
    } else {
        fib.family = AF_INET;
        fib.__bindgen_anon_3.ipv4_src = src.0[3];
        fib.__bindgen_anon_4.ipv4_dst = dst.0[3];
    }
    let rc = unsafe { helpers::bpf_fib_lookup(raw(ctx).cast(), &raw mut fib, size_of::<bpf_fib_lookup>() as i32, 0) };
    // Without a neighbor entry the redirect resolves it.
    if rc != BPF_FIB_LKUP_RET_SUCCESS.into() && rc != BPF_FIB_LKUP_RET_NO_NEIGH.into() {
        return None;
    }
    Some((fib.ifindex, NextHop { family: fib.family, addr: unsafe { fib.__bindgen_anon_4.ipv6_dst } }))
}

#[inline(always)]
fn redirect_neigh(ifindex: u32, next_hop: NextHop) -> i32 {
    let mut nh: bpf_redir_neigh = unsafe { core::mem::zeroed() };
    nh.nh_family = next_hop.family.into();
    nh.__bindgen_anon_1.ipv6_nh = next_hop.addr;
    unsafe { helpers::bpf_redirect_neigh(ifindex, &raw mut nh, size_of::<bpf_redir_neigh>() as i32, 0) as i32 }
}

/// The checksum of a header whose checksum field is zero.
#[inline(always)]
fn checksum(ip: &Ipv4) -> u16 {
    let words: &[u16; IPV4_LEN / 2] = unsafe { &*core::ptr::from_ref(ip).cast() };
    let mut sum: u32 = words.iter().map(|w| u32::from(*w)).sum();
    sum = (sum & 0xffff) + (sum >> 16);
    sum = (sum & 0xffff) + (sum >> 16);
    !sum as u16
}
