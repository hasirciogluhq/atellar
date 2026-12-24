//! The content of the table: from [`State`] to sets, chains and rules.

use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use anyhow::Result;
use atellar_api::v1;
use atellar_datapath_abi::ENCAP_PORT;
use nix::libc;

use crate::{
    Service, State,
    netlink::Batch,
    policy::{ALLOW_FIELDS, addresses, compile_allow, port_key, proto_key},
    table::{
        ADDR4, ADDR6, ANONYMOUS, Element,
        Field::{self, Dst, Port, Proto, Src},
        IFNAME, INTEGER, INTERVAL, MARK, NFT_META_SDIFNAME, PORT, Rule, Set, Table, VERDICT, Value, Verdict, key_type,
        octets, reg,
    },
};

const HAIRPIN4: IpAddr = IpAddr::V4(Ipv4Addr::new(169, 254, 1, 2));
const HAIRPIN6: IpAddr = IpAddr::V6(Ipv6Addr::new(0xfd00, 0xa7e1, 0, 0, 0, 0, 0, 2));
/// Name prefix of every interface of a routing domain.
const DOMAIN_LINKS: &[u8] = b"atl";
const IPS_DST_NAT: u32 = 0x20;
const CT_STATE_ESTABLISHED_RELATED: u32 = 0x2 | 0x4;
const IP_CT_DIR_REPLY: u8 = 1;
const FAMILIES: [bool; 2] = [false, true];

pub fn build(state: &State) -> Result<Batch> {
    let mut t = Table::reset();
    let egress: Vec<Element> =
        state.zones.iter().filter(|z| z.egress).map(|z| zone_key(z.zone).to_vec().into()).collect();
    let egress = t.set("egress", &[MARK], &[], 0, &egress);
    let vrf_zone: Vec<Element> = state
        .zones
        .iter()
        .map(|z| Element { value: Value::Data(zone_key(z.zone).into()), ..ifname(&z.vrf).into() })
        .collect();
    let vrf_zone = t.set("vrf_zone", &[IFNAME], &[MARK], 0, &vrf_zone);

    t.base_chain("raw_pre", "filter", libc::NF_INET_PRE_ROUTING, libc::NF_IP_PRI_RAW);
    t.base_chain("raw_out", "filter", libc::NF_INET_LOCAL_OUT, libc::NF_IP_PRI_RAW);
    t.base_chain("mangle_pre", "filter", libc::NF_INET_PRE_ROUTING, libc::NF_IP_PRI_MANGLE);
    t.base_chain("nat_pre", "nat", libc::NF_INET_PRE_ROUTING, libc::NF_IP_PRI_NAT_DST);
    t.base_chain("nat_post", "nat", libc::NF_INET_POST_ROUTING, libc::NF_IP_PRI_NAT_SRC);
    t.base_chain("forward", "filter", libc::NF_INET_FORWARD, libc::NF_IP_PRI_FILTER);
    t.base_chain("input", "filter", libc::NF_INET_LOCAL_IN, libc::NF_IP_PRI_FILTER);

    let service_addrs = FAMILIES.map(|v6| services(&mut t, v6, &state.services));

    // Zones: unmarked packets keep zone 0; Service addresses and everything
    // routed inside the domain (oif atl*, or local/no route: no oif) get a
    // zone in both directions; what leaves to the uplink of an egress domain
    // gets it on the original direction only.
    t.rule("raw_pre", zone().eq(reg(0), &zone_key(0)).verdict(Verdict::Return));
    for (v6, addrs) in FAMILIES.into_iter().zip(&service_addrs) {
        let rule = Rule::new().family(v6).load(v6, &[Field::Zone, Dst]).in_set(addrs, reg(0));
        t.rule("raw_pre", rule.set_ct(libc::NFT_CT_ZONE, reg(0)).verdict(Verdict::Accept));
    }
    t.rule(
        "raw_pre",
        zone()
            .in_set(&egress, reg(0))
            .route_oifname(reg(4))
            .ne(reg(4), DOMAIN_LINKS)
            .ne(reg(4), &[0])
            .set_ct_original_zone(reg(0))
            .verdict(Verdict::Accept),
    );
    t.rule("raw_pre", zone().set_ct(libc::NFT_CT_ZONE, reg(0)));
    t.rule(
        "raw_out",
        Rule::new()
            .meta(libc::NFT_META_OIFNAME, reg(0))
            .map(&vrf_zone, reg(0), reg(0))
            .set_ct(libc::NFT_CT_ZONE, reg(0)),
    );

    // Internet egress: masquerade, remember the zone, restore it on replies.
    t.rule(
        "nat_post",
        zone()
            .in_set(&egress, reg(0))
            .meta(libc::NFT_META_OIFNAME, reg(4))
            .ne(reg(4), DOMAIN_LINKS)
            .set_ct(libc::NFT_CT_MARK, reg(0))
            .masquerade(),
    );
    t.rule(
        "mangle_pre",
        Rule::new()
            .ct(libc::NFT_CT_DIRECTION, reg(0))
            .eq(reg(0), &[IP_CT_DIR_REPLY])
            .ct(libc::NFT_CT_MARK, reg(0))
            .ne(reg(0), &[0; 4])
            .set_meta(libc::NFT_META_MARK, reg(0)),
    );

    if let (Some(zone), Some(policy)) = (state.default_zone, state.policy) {
        enforce(&mut t, zone, policy)?;
    }

    // Encapsulated packets only from backbone interfaces.
    let backbone: Vec<Element> = state.backbone.iter().map(|name| ifname(name).into()).collect();
    let backbone = t.set("backbone", &[IFNAME], &[], 0, &backbone);
    t.rule(
        "input",
        Rule::new()
            .meta(libc::NFT_META_L4PROTO, reg(0))
            .eq(reg(0), &[libc::IPPROTO_UDP as u8])
            .load(false, &[Port])
            .eq(reg(0), &ENCAP_PORT.to_be_bytes())
            .meta(libc::NFT_META_IIFNAME, reg(0))
            .not_in_set(&backbone, reg(0))
            .verdict(Verdict::Drop),
    );
    Ok(t.finish())
}

/// Adds the DNAT fallback and hairpin SNAT of one family and returns the set
/// of zone . Service address.
fn services(t: &mut Table, v6: bool, services: &[Service]) -> Set {
    let (mut targets, mut addrs, mut hairpins) = (Vec::new(), BTreeSet::new(), BTreeSet::new());
    for (n, svc) in services.iter().enumerate() {
        let addr = svc.addr.ip().to_canonical();
        if addr.is_ipv6() != v6 {
            continue;
        }
        let zone_addr = [&zone_key(svc.zone)[..], &octets(addr)].concat();
        let mut verdict = Verdict::Drop;
        if !svc.backends.is_empty() {
            let chain = format!("svc{n}");
            t.chain(&chain);
            dnat(t, &chain, v6, &svc.backends);
            verdict = Verdict::Goto(chain);
            hairpins.extend(svc.backends.iter().map(|b| octets(b.ip().to_canonical()).repeat(2)));
        }
        let key = [&zone_addr[..], &proto_key(svc.proto), &port_key(svc.addr.port())].concat();
        targets.push(Element { value: Value::Verdict(verdict), ..key.into() });
        addrs.insert(zone_addr);
    }
    let elements = |keys: BTreeSet<Vec<u8>>| keys.into_iter().map(Element::from).collect::<Vec<_>>();
    let fam = suffix(v6);
    let fields = [Field::Zone, Dst, Proto, Port];
    let targets = t.set(&format!("svc{fam}"), &key_type(v6, &fields), &[VERDICT], 0, &targets);
    let addrs = t.set(&format!("svc_addr{fam}"), &key_type(v6, &fields[..2]), &[], 0, &elements(addrs));
    let hairpins = t.set(&format!("hairpin{fam}"), &key_type(v6, &[Src, Dst]), &[], 0, &elements(hairpins));

    t.rule("nat_pre", Rule::new().family(v6).load(v6, &fields).map(&targets, reg(0), libc::NFT_REG_VERDICT));
    // A container reaching itself through its Service: the reply must come
    // back through the host, so the source becomes the hairpin address.
    t.rule(
        "nat_post",
        Rule::new()
            .family(v6)
            .ct(libc::NFT_CT_STATUS, reg(0))
            .and(reg(0), IPS_DST_NAT)
            .ne(reg(0), &[0; 4])
            .load(v6, &[Src, Dst])
            .in_set(&hairpins, reg(0))
            .snat(if v6 { HAIRPIN6 } else { HAIRPIN4 }),
    );
    addrs
}

/// Fills a Service chain: a random backend.
fn dnat(t: &mut Table, chain: &str, v6: bool, backends: &[SocketAddr]) {
    let elements: Vec<Element> = backends
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let target = [&octets(b.ip().to_canonical())[..], &port_key(b.port())].concat();
            Element { value: Value::Data(target), ..(i as u32).to_ne_bytes().to_vec().into() }
        })
        .collect();
    let (addr, words) = if v6 { (ADDR6, 4) } else { (ADDR4, 1) };
    let map = t.set("__map%d", &[INTEGER], &[addr, PORT], ANONYMOUS, &elements);
    // The backend address starts at reg(4), its port follows it.
    t.rule(
        chain,
        Rule::new().random(backends.len(), reg(0)).map(&map, reg(0), reg(4)).dnat(v6, reg(4), reg(4 + words)),
    );
}

/// Enforces the PolicySet on new connections of the Default domain from local
/// containers:
///
/// ```text
/// (src not in egress_restricted  or src . dst . proto . port in egress_allow)
/// and (dst not in ingress_restricted or ... in ingress_allow)
/// ```
///
/// The allow checks are chains that return on a match and drop otherwise, so a
/// packet whose fields cannot be loaded is dropped too.
fn enforce(t: &mut Table, default_zone: u16, policy: &v1::PolicySet) -> Result<()> {
    t.rule("forward", zone().ne(reg(0), &zone_key(default_zone)).verdict(Verdict::Accept));
    t.rule(
        "forward",
        Rule::new()
            .ct(libc::NFT_CT_STATE, reg(0))
            .and(reg(0), CT_STATE_ESTABLISHED_RELATED)
            .ne(reg(0), &[0; 4])
            .verdict(Verdict::Accept),
    );
    // Decapsulated from another node (re-entered through atl-tx): checked there.
    t.rule("forward", Rule::new().meta(NFT_META_SDIFNAME, reg(0)).eq(reg(0), b"atl-tx").verdict(Verdict::Accept));
    for (direction, side, restricted, allow) in [
        ("egress", Src, &policy.egress_restricted, &policy.egress_allow),
        ("ingress", Dst, &policy.ingress_restricted, &policy.ingress_allow),
    ] {
        let families = FAMILIES.into_iter().zip(addresses(restricted)?).zip(compile_allow(allow, side)?);
        for ((v6, restricted), allow) in families {
            let name = format!("{direction}{}", suffix(v6));
            t.chain(&name);
            for (part, (fields, ranges)) in ALLOW_FIELDS.into_iter().zip(&allow).enumerate() {
                let set = t.set(&format!("{name}_allow{part}"), &key_type(v6, fields), &[], INTERVAL, ranges);
                t.rule(&name, Rule::new().load(v6, fields).in_set(&set, reg(0)).verdict(Verdict::Return));
            }
            t.rule(&name, Rule::new().verdict(Verdict::Drop));
            let restricted = t.set(&format!("{name}_restricted"), &key_type(v6, &[side]), &[], 0, &restricted);
            let rule = Rule::new().family(v6).load(v6, &[side]).in_set(&restricted, reg(0));
            t.rule("forward", rule.verdict(Verdict::Jump(name)));
        }
    }
    Ok(())
}

/// Starts a rule with the packet's zone in `reg(0)`.
fn zone() -> Rule {
    Rule::new().load(false, &[Field::Zone])
}

/// A zone as `meta mark & 0xffff` leaves it in a register: meta, ct and numgen
/// values are in host byte order.
fn zone_key(zone: u16) -> [u8; 4] {
    u32::from(zone).to_ne_bytes()
}

/// An interface name as `meta iifname` loads it.
fn ifname(name: &str) -> Vec<u8> {
    let mut b = name.as_bytes().to_vec();
    b.resize(libc::IFNAMSIZ, 0);
    b
}

fn suffix(v6: bool) -> &'static str {
    if v6 { "6" } else { "4" }
}
