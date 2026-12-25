//! The content of the table: from [`State`] to sets, chains and rules.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use anyhow::Result;
use atellar_api::v1;
use atellar_datapath_abi::{ENCAP_PORT, PUBLIC_MARK};
use nix::libc;

use crate::{
    Grant, PublicPort, Service, State,
    netlink::Batch,
    policy::{ALLOW_FIELDS, addresses, compile_allow, port_key, proto_key},
    table::{
        ADDR4, ADDR6, ANONYMOUS, Element,
        Field::{self, CtMark, Dst, Port, Proto, Src},
        IFNAME, INTEGER, INTERVAL, IP_CT_DIR_ORIGINAL, MARK, NFT_META_SDIFNAME, PORT, Rule, Set, Table, VERDICT, Value,
        Verdict, key_type, octets, reg,
    },
};

const HAIRPIN4: IpAddr = IpAddr::V4(Ipv4Addr::new(169, 254, 1, 2));
const HAIRPIN6: IpAddr = IpAddr::V6(Ipv6Addr::new(0xfd00, 0xa7e1, 0, 0, 0, 0, 0, 2));
/// Source of granted connections inside the target domain. Replies to it are
/// looked up in zone 0, where SNAT keeps equal targets of two domains apart.
const GRANT4: IpAddr = IpAddr::V4(Ipv4Addr::new(169, 254, 1, 4));
const GRANT6: IpAddr = IpAddr::V6(Ipv6Addr::new(0xfd00, 0xa7e1, 0, 0, 0, 0, 0, 4));
/// Set in the ct mark of granted connections, next to the target zone.
const GRANTED: u32 = 0x1_0000;
/// Name prefix of every interface of a routing domain.
const DOMAIN_LINKS: &[u8] = b"atl";
const VRF_LINKS: &[u8] = b"atl-vrf";
const DNS_PORT: u16 = 53;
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

    // Zones: unmarked packets keep zone 0; Service addresses and everything
    // routed inside the domain (oif atl*, or local/no route: no oif) get a
    // zone in both directions; what leaves to the uplink of an egress domain
    // gets it on the original direction only.
    t.rule("raw_pre", zone().eq(reg(0), &zone_key(0)).verdict(Verdict::Return));
    grants(&mut t, state.default_zone, &state.grants);
    if !state.public.is_empty() {
        public(&mut t, state);
    }
    for v6 in FAMILIES {
        let addrs = services(&mut t, v6, &state.services);
        let rule = Rule::new().family(v6).load(v6, &[Field::Zone, Dst]).in_set(&addrs, reg(0));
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
        enforce(&mut t, zone, policy, !state.public.is_empty())?;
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
    from_containers(&mut t);
    Ok(t.finish())
}

/// Lets containers reach nothing on their node but the DNS server: sockets of
/// the host that listen on every address would also answer on the node's DNS
/// and link-local addresses in every domain. Answers to connections of the node
/// (probes, ingress tunnels) come in, as does ICMP, which IPv6 needs.
fn from_containers(t: &mut Table) {
    let allowed = [libc::IPPROTO_TCP, libc::IPPROTO_UDP].map(|p| [proto_key(p as u8), port_key(DNS_PORT)].concat());
    let allowed = t.set("node_ports", &key_type(false, &[Proto, Port]), &[], 0, &elements(allowed.into()));
    t.chain("node");
    t.rule("input", zone().ne(reg(0), &zone_key(0)).verdict(Verdict::Goto("node".into())));
    t.rule(
        "node",
        Rule::new()
            .ct(libc::NFT_CT_STATE, reg(0))
            .and(reg(0), CT_STATE_ESTABLISHED_RELATED)
            .ne(reg(0), &[0; 4])
            .verdict(Verdict::Accept),
    );
    for icmp in [libc::IPPROTO_ICMP, libc::IPPROTO_ICMPV6] {
        t.rule(
            "node",
            Rule::new().meta(libc::NFT_META_L4PROTO, reg(0)).eq(reg(0), &[icmp as u8]).verdict(Verdict::Accept),
        );
    }
    t.rule("node", Rule::new().load(false, &[Proto, Port]).in_set(&allowed, reg(0)).verdict(Verdict::Accept));
    t.rule("node", Rule::new().verdict(Verdict::Drop));
}

/// Connects the Default domain to granted addresses of other domains. A granted
/// connection has [`GRANTED`] and its target zone in the ct mark, and every
/// packet of it, in both directions, is checked against the grants, so removing
/// one cuts its connections:
///
/// ```text
/// raw     zone of the Default domain on the original direction only
/// mangle  drop unless original src . dst . proto . dport is granted, then
///         original: ct mark and skb mark = target domain, where routing goes on
///         reply:    from the target domain only; skb mark = Default domain
/// nat     DNAT to the target, SNAT to the grant address
/// ```
///
/// The rules do not depend on grants being there: connections of the previous
/// table may still exist.
fn grants(t: &mut Table, default_zone: Option<u16>, grants: &[Grant]) {
    let mark = |g: &Grant| GRANTED | u32::from(g.service.zone);
    let default_zone = zone_key(default_zone.unwrap_or_default());
    let tenants: BTreeSet<Vec<u8>> =
        grants.iter().map(|g| [mark(g).to_ne_bytes(), zone_key(g.service.zone)].concat()).collect();
    let tenants = t.set("grant_zones", &key_type(false, &[CtMark, Field::Zone]), &[], 0, &elements(tenants));

    // A VRF hands its packets to prerouting again, after they were rewritten.
    t.rule(
        "mangle_pre",
        Rule::new().meta(libc::NFT_META_IIFNAME, reg(0)).eq(reg(0), VRF_LINKS).verdict(Verdict::Accept),
    );
    for v6 in FAMILIES {
        let fam = suffix(v6);
        let (mut addrs, mut allowed, mut targets) = (BTreeMap::new(), BTreeSet::new(), Vec::new());
        for g in grants.iter().filter(|g| g.service.is_ipv6() == v6) {
            let addr = octets(g.service.addr.ip().to_canonical());
            addrs.insert([&default_zone[..], &addr].concat(), mark(g).to_ne_bytes());
            let port = [proto_key(g.service.proto), port_key(g.service.addr.port())].concat();
            for source in g.sources.iter().map(IpAddr::to_canonical).filter(|s| s.is_ipv6() == v6) {
                allowed.insert([&octets(source)[..], &addr, &port].concat());
            }
            targets.push((mark(g), &g.service));
        }
        let addrs: Vec<Element> =
            addrs.into_iter().map(|(k, mark)| Element { value: Value::Data(mark.into()), ..k.into() }).collect();
        let addrs = t.set(&format!("grant_addr{fam}"), &key_type(v6, &[Field::Zone, Dst]), &[MARK], 0, &addrs);
        let allowed =
            t.set(&format!("grant{fam}"), &key_type(v6, &[Src, Dst, Proto, Port]), &[], 0, &elements(allowed));
        let snat = if v6 { GRANT6 } else { GRANT4 };
        let to_snat = || Rule::new().family(v6).load(v6, &[Dst]).eq(reg(0), &octets(snat));
        // 5.10 has no plain membership test on a map: load the value.
        let to_grant = || Rule::new().family(v6).load(v6, &[Field::Zone, Dst]).map(&addrs, reg(0), reg(8));

        t.rule("raw_pre", to_snat().verdict(Verdict::Accept));
        t.rule("raw_pre", to_grant().set_ct_original_zone(reg(0)).verdict(Verdict::Accept));

        let (check, pass) = (format!("grant_check{fam}"), format!("grant_pass{fam}"));
        t.chain(&pass);
        t.rule(
            &pass,
            to_grant()
                .set_ct(libc::NFT_CT_MARK, reg(8))
                .and(reg(8), 0xffff)
                .set_meta(libc::NFT_META_MARK, reg(8))
                .verdict(Verdict::Accept),
        );
        t.rule(
            &pass,
            Rule::new()
                .ct(libc::NFT_CT_DIRECTION, reg(0))
                .eq(reg(0), &[IP_CT_DIR_REPLY])
                .load(false, &[CtMark, Field::Zone])
                .in_set(&tenants, reg(0))
                .immediate(reg(0), &default_zone)
                .set_meta(libc::NFT_META_MARK, reg(0))
                .verdict(Verdict::Accept),
        );
        t.rule(&pass, Rule::new().verdict(Verdict::Drop));
        t.chain(&check);
        t.rule(&check, Rule::new().load_original(v6).in_set(&allowed, reg(0)).verdict(Verdict::Goto(pass)));
        t.rule(&check, Rule::new().verdict(Verdict::Drop));

        t.rule("mangle_pre", to_grant().verdict(Verdict::Goto(check.clone())));
        t.rule("mangle_pre", Rule::new().family(v6).granted().verdict(Verdict::Goto(check)));
        t.rule("mangle_pre", to_snat().verdict(Verdict::Drop));

        balance(t, v6, "grant_svc", CtMark, targets);
        t.rule("nat_post", Rule::new().family(v6).granted().immediate(reg(0), &octets(snat)).snat(v6, reg(0)));
    }
}

/// Leads connections to public ports of containers. They have [`PUBLIC_MARK`] and
/// the zone of the container in the ct mark. Clients outside have zone 0, like
/// the answers to them; a container of this node has the zone of its domain on
/// the original direction and reaches the port as if it came from another node,
/// with the node's address as its source. That takes egress, too:
///
/// ```text
/// raw     answers: zone on the original direction only, also without egress
/// nat     DNAT to the container, SNAT for clients of this node
/// mangle  original: skb mark = ct mark, the domain of the container
///         reply:    from that domain only; skb mark = where the client is
/// ```
fn public(t: &mut Table, state: &State) {
    let mark = |zone: u16| PUBLIC_MARK | u32::from(zone);
    let clients: Vec<Element> = std::iter::once(0)
        .chain(state.zones.iter().filter(|z| z.egress).map(|z| z.zone))
        .map(|z| Element { value: Value::Data(mark(z).to_ne_bytes().into()), ..zone_key(z).to_vec().into() })
        .collect();
    let clients = t.set("public_client", &[MARK], &[MARK], 0, &clients);
    let servers = state.zones.iter().map(|z| [mark(z.zone).to_ne_bytes(), zone_key(z.zone)].concat()).collect();
    let servers = t.set("public_zone", &key_type(false, &[CtMark, Field::Zone]), &[], 0, &elements(servers));

    t.rule(
        "mangle_pre",
        Rule::new()
            .public()
            .ct(libc::NFT_CT_DIRECTION, reg(0))
            .eq(reg(0), &[IP_CT_DIR_ORIGINAL])
            .ct(libc::NFT_CT_MARK, reg(0))
            .set_meta(libc::NFT_META_MARK, reg(0))
            .verdict(Verdict::Accept),
    );
    t.rule(
        "mangle_pre",
        Rule::new()
            .public()
            .load(false, &[CtMark, Field::Zone])
            .in_set(&servers, reg(0))
            .ct_original(libc::NFT_CT_ZONE, reg(0))
            .map(&clients, reg(0), reg(0))
            .set_meta(libc::NFT_META_MARK, reg(0))
            .verdict(Verdict::Accept),
    );
    t.rule("mangle_pre", Rule::new().public().verdict(Verdict::Drop));

    for v6 in FAMILIES {
        let fam = suffix(v6);
        let ports = || state.public.iter().filter(|p| p.addr.is_ipv6() == v6);
        let sources = ports().map(|p| [&zone_key(p.zone)[..], &octets(p.addr)].concat()).collect();
        let sources =
            t.set(&format!("public_src{fam}"), &key_type(v6, &[Field::Zone, Src]), &[], 0, &elements(sources));
        let link_local: &[u8] = if v6 { &[0xfd, 0, 0xa7, 0xe1] } else { &[169, 254] };
        t.rule(
            "raw_pre",
            Rule::new()
                .family(v6)
                .load(v6, &[Dst])
                .ne(reg(0), link_local)
                .load(v6, &[Field::Zone, Src])
                .in_set(&sources, reg(0))
                .route_oifname(reg(4))
                .ne(reg(4), DOMAIN_LINKS)
                .set_ct_original_zone(reg(0))
                .verdict(Verdict::Accept),
        );

        let own = state.addresses.iter().map(IpAddr::to_canonical).filter(|a| a.is_ipv6() == v6);
        let own =
            t.set(&format!("public_addr{fam}"), &key_type(v6, &[Dst]), &[], 0, &elements(own.map(octets).collect()));
        let element = |p: &PublicPort, target: &[u8]| {
            let key = |port: &u16| [proto_key(p.proto), port_key(*port)].concat();
            Element {
                end: Some(key(p.ports.end())),
                value: Value::Data([&mark(p.zone).to_ne_bytes()[..], &octets(p.addr), target].concat()),
                ..key(p.ports.start()).into()
            }
        };
        let (addr, words) = if v6 { (ADDR6, 4) } else { (ADDR4, 1) };
        let same: Vec<_> = ports().filter(|p| p.target == *p.ports.start()).map(|p| element(p, &[])).collect();
        let other: Vec<_> =
            ports().filter(|p| p.target != *p.ports.start()).map(|p| element(p, &port_key(p.target))).collect();
        let fields = [Proto, Port];
        let same = t.set(&format!("public{fam}"), &key_type(v6, &fields), &[MARK, addr], INTERVAL, &same);
        let other = t.set(&format!("public_port{fam}"), &key_type(v6, &fields), &[MARK, addr, PORT], INTERVAL, &other);
        for (map, port) in [(&same, None), (&other, Some(reg(5 + words)))] {
            t.rule(
                "nat_pre",
                Rule::new()
                    .family(v6)
                    .ct_original(libc::NFT_CT_ZONE, reg(0))
                    .map(&clients, reg(0), reg(0))
                    .load(v6, &[Dst])
                    .in_set(&own, reg(0))
                    .load(v6, &fields)
                    .map(map, reg(0), reg(4))
                    .set_ct(libc::NFT_CT_MARK, reg(4))
                    .set_meta(libc::NFT_META_MARK, reg(4))
                    .dnat(v6, reg(5), port),
            );
        }
        t.rule(
            "nat_post",
            Rule::new().family(v6).public().client_inside().load_original_dst(v6, reg(0)).snat(v6, reg(0)),
        );
    }
}

/// Adds the DNAT fallback and hairpin SNAT of one family and returns the set
/// of zone . Service address.
fn services(t: &mut Table, v6: bool, services: &[Service]) -> Set {
    let services = || services.iter().filter(|s| s.is_ipv6() == v6);
    // The answer to a hairpin address belongs to the connection of the Service,
    // it is no traffic to the uplink.
    let hairpin = if v6 { HAIRPIN6 } else { HAIRPIN4 };
    let addrs = services()
        .flat_map(|s| [s.addr.ip().to_canonical(), hairpin].map(|ip| [&zone_key(s.zone)[..], &octets(ip)].concat()))
        .collect();
    let hairpins = services().flat_map(|s| &s.backends).map(|b| octets(b.ip().to_canonical()).repeat(2)).collect();
    let fam = suffix(v6);
    let addrs = t.set(&format!("svc_addr{fam}"), &key_type(v6, &[Field::Zone, Dst]), &[], 0, &elements(addrs));
    let hairpins = t.set(&format!("hairpin{fam}"), &key_type(v6, &[Src, Dst]), &[], 0, &elements(hairpins));

    balance(t, v6, "svc", Field::Zone, services().map(|s| (s.zone.into(), s)));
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
            .immediate(reg(0), &octets(hairpin))
            .snat(v6, reg(0)),
    );
    addrs
}

/// Sends new connections to a Service to one of its backends. `key` is the
/// field that tells Services with equal addresses apart, with its value in
/// front of each Service.
fn balance<'a>(
    t: &mut Table,
    v6: bool,
    name: &str,
    key: Field,
    services: impl IntoIterator<Item = (u32, &'a Service)>,
) {
    let name = format!("{name}{}", suffix(v6));
    let mut targets = Vec::new();
    for (n, (id, svc)) in services.into_iter().enumerate() {
        let mut verdict = Verdict::Drop;
        if !svc.backends.is_empty() {
            let chain = format!("{name}_{n}");
            t.chain(&chain);
            dnat(t, &chain, v6, &svc.backends);
            verdict = Verdict::Goto(chain);
        }
        let addr = octets(svc.addr.ip().to_canonical());
        let key = [&id.to_ne_bytes()[..], &addr, &proto_key(svc.proto), &port_key(svc.addr.port())].concat();
        targets.push(Element { value: Value::Verdict(verdict), ..key.into() });
    }
    let fields = [key, Dst, Proto, Port];
    let targets = t.set(&name, &key_type(v6, &fields), &[VERDICT], 0, &targets);
    t.rule("nat_pre", Rule::new().family(v6).load(v6, &fields).map(&targets, reg(0), libc::NFT_REG_VERDICT));
}

fn elements(keys: BTreeSet<Vec<u8>>) -> Vec<Element> {
    keys.into_iter().map(Element::from).collect()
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
        Rule::new().random(backends.len(), reg(0)).map(&map, reg(0), reg(4)).dnat(v6, reg(4), Some(reg(4 + words))),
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
/// packet whose fields cannot be loaded is dropped too. A container using a
/// public port of its own node is checked as if the port were on another one:
/// it goes to the node's address, and comes from it.
fn enforce(t: &mut Table, default_zone: u16, policy: &v1::PolicySet, public: bool) -> Result<()> {
    t.rule(
        "forward",
        Rule::new()
            .ct(libc::NFT_CT_STATE, reg(0))
            .and(reg(0), CT_STATE_ESTABLISHED_RELATED)
            .ne(reg(0), &[0; 4])
            .verdict(Verdict::Accept),
    );
    if public {
        t.chain("public");
        t.rule("forward", Rule::new().public().client_inside().verdict(Verdict::Goto("public".into())));
    }
    t.rule("forward", zone().ne(reg(0), &zone_key(default_zone)).verdict(Verdict::Accept));
    // Decapsulated from another node (re-entered through atl-tx): checked there.
    t.rule("forward", Rule::new().meta(NFT_META_SDIFNAME, reg(0)).eq(reg(0), b"atl-tx").verdict(Verdict::Accept));
    for (direction, side, restricted, allow) in [
        ("egress", Src, &policy.egress_restricted, &policy.egress_allow),
        ("ingress", Dst, &policy.ingress_restricted, &policy.ingress_allow),
    ] {
        let families = FAMILIES.into_iter().zip(addresses(restricted)?).zip(compile_allow(allow, side)?);
        for ((v6, restricted), allow) in families {
            let name = format!("{direction}{}", suffix(v6));
            let public_name = format!("public_{name}");
            t.chain(&name);
            if public {
                t.chain(&public_name);
            }
            for (part, (fields, ranges)) in ALLOW_FIELDS.into_iter().zip(&allow).enumerate() {
                let set = t.set(&format!("{name}_allow{part}"), &key_type(v6, fields), &[], INTERVAL, ranges);
                t.rule(&name, Rule::new().load(v6, fields).in_set(&set, reg(0)).verdict(Verdict::Return));
                if public {
                    let rule = match side {
                        Src => Rule::new().load_original(v6),
                        _ => Rule::new().load(v6, fields).load_original_dst(v6, reg(0)),
                    };
                    t.rule(&public_name, rule.in_set(&set, reg(0)).verdict(Verdict::Return));
                }
            }
            t.rule(&name, Rule::new().verdict(Verdict::Drop));
            let restricted = t.set(&format!("{name}_restricted"), &key_type(v6, &[side]), &[], 0, &restricted);
            let rule = || Rule::new().family(v6).load(v6, &[side]).in_set(&restricted, reg(0));
            t.rule("forward", rule().verdict(Verdict::Jump(name)));
            if public {
                t.rule(&public_name, Rule::new().verdict(Verdict::Drop));
                let rule = match side {
                    // The zone of the client: other domains have equal addresses.
                    Src => Rule::new().ct_original(libc::NFT_CT_ZONE, reg(0)),
                    _ => zone(),
                };
                let rule = rule.eq(reg(0), &zone_key(default_zone)).family(v6).load(v6, &[side]);
                t.rule("public", rule.in_set(&restricted, reg(0)).verdict(Verdict::Jump(public_name)));
            }
        }
    }
    if public {
        t.rule("public", Rule::new().verdict(Verdict::Accept));
    }
    Ok(())
}

impl Rule {
    /// Goes on for packets of a connection to a public port.
    fn public(self) -> Self {
        self.ct(libc::NFT_CT_MARK, reg(0)).and(reg(0), PUBLIC_MARK).ne(reg(0), &[0; 4])
    }

    /// Goes on for packets of a connection that a container of this node began.
    fn client_inside(self) -> Self {
        self.ct_original(libc::NFT_CT_ZONE, reg(0)).ne(reg(0), &zone_key(0))
    }

    /// Goes on for packets of a granted connection.
    fn granted(self) -> Self {
        self.ct(libc::NFT_CT_MARK, reg(0)).and(reg(0), GRANTED).ne(reg(0), &[0; 4])
    }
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
