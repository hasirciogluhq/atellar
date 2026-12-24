//! Compiles NetworkPolicy allow entries and address lists to set elements.

use std::{
    collections::{BTreeSet, HashMap},
    net::IpAddr,
};

use anyhow::{Context, Result, bail};
use atellar_api::v1;
use ipnet::IpNet;
use nix::libc::{IPPROTO_TCP, IPPROTO_UDP};

use crate::table::{Element, Field, octets};

/// The allow entries of one family, split by what they match: the address
/// pair (any protocol), plus the protocol (any port), plus the port.
///
/// The kernel's set of concatenated ranges rejects overlapping elements. The
/// restricted side of an entry is always a single address, so within one part
/// only entries that differ in nothing but the peer range can overlap; their
/// ranges are aggregated to disjoint ones.
pub type Allow = [Vec<Element>; 3];

/// The fields of a set key, by part of [`Allow`].
pub const ALLOW_FIELDS: [&[Field]; 3] = [
    &[Field::Src, Field::Dst],
    &[Field::Src, Field::Dst, Field::Proto],
    &[Field::Src, Field::Dst, Field::Proto, Field::Port],
];

/// Concatenated set keys pad every field to 4 bytes.
pub fn proto_key(proto: u8) -> [u8; 4] {
    [proto, 0, 0, 0]
}

pub fn port_key(port: u16) -> [u8; 4] {
    let [high, low] = port.to_be_bytes();
    [high, low, 0, 0]
}

/// Encodes allow entries as src . dst [. l4proto [. dport]] ranges, for IPv4
/// and IPv6. `restricted` is the side holding the restricted container.
pub fn compile_allow(entries: &[v1::PolicyEntry], restricted: Field) -> Result<[Allow; 2]> {
    let mut groups: HashMap<(IpAddr, Vec<[u8; 4]>), Vec<IpNet>> = HashMap::new();
    for e in entries {
        let (src, dst) = (parse_net(&e.src)?, parse_net(&e.dst)?);
        let (container, peer) = if restricted == Field::Src { (src, dst) } else { (dst, src) };
        if container.prefix_len() != container.max_prefix_len() {
            bail!("policy entry {} -> {}: {container} is not a single address", e.src, e.dst);
        }
        if src.addr().is_ipv4() != dst.addr().is_ipv4() {
            bail!("policy entry {} -> {} mixes families", e.src, e.dst);
        }
        let port = u16::try_from(e.port).with_context(|| format!("policy entry port {}", e.port))?;
        let proto = match e.protocol.as_known() {
            Some(v1::Protocol::Unspecified) => None,
            Some(v1::Protocol::Tcp) => Some(IPPROTO_TCP as u8),
            Some(v1::Protocol::Udp) => Some(IPPROTO_UDP as u8),
            _ => bail!("policy entry protocol {:?}", e.protocol),
        };
        let mut service = Vec::new();
        if let Some(proto) = proto {
            service.push(proto_key(proto));
            if port != 0 {
                service.push(port_key(port));
            }
        }
        groups.entry((container.addr(), service)).or_default().push(peer);
    }
    let mut out: [Allow; 2] = Default::default();
    for ((container, service), peers) in groups {
        let container = octets(container);
        let key = |peer: IpAddr| {
            let peer = octets(peer);
            let (src, dst) = if restricted == Field::Src { (&container, &peer) } else { (&peer, &container) };
            [&src[..], dst, service.as_flattened()].concat()
        };
        for peer in IpNet::aggregate(&peers) {
            let element = Element { end: Some(key(peer.broadcast())), ..key(peer.network()).into() };
            out[usize::from(peer.addr().is_ipv6())][service.len()].push(element);
        }
    }
    for part in out.as_flattened_mut() {
        part.sort_by(|a, b| a.key.cmp(&b.key));
    }
    Ok(out)
}

/// Splits single addresses (restricted containers) by family.
pub fn addresses(list: &[String]) -> Result<[Vec<Element>; 2]> {
    let mut out: [Vec<Element>; 2] = Default::default();
    for addr in list.iter().map(|s| parse_addr(s)).collect::<Result<BTreeSet<_>>>()? {
        out[usize::from(addr.is_ipv6())].push(octets(addr).into());
    }
    Ok(out)
}

fn parse_addr(s: &str) -> Result<IpAddr> {
    Ok(s.parse::<IpAddr>().with_context(|| format!("policy address {s:?}"))?.to_canonical())
}

/// Parses an address or a CIDR.
fn parse_net(s: &str) -> Result<IpNet> {
    if s.contains('/') { s.parse().with_context(|| format!("policy CIDR {s:?}")) } else { Ok(parse_addr(s)?.into()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(src: &str, dst: &str, protocol: v1::Protocol, port: i32) -> v1::PolicyEntry {
        v1::PolicyEntry { src: src.into(), dst: dst.into(), protocol: protocol.into(), port, ..Default::default() }
    }

    fn ip(s: &str) -> Vec<u8> {
        octets(s.parse().unwrap())
    }

    fn range(start: &[&str], end: &[&str], service: &[[u8; 4]]) -> Element {
        let key = |addrs: &[&str]| [addrs.iter().flat_map(|a| ip(a)).collect(), service.concat()].concat();
        Element { end: Some(key(end)), ..key(start).into() }
    }

    #[test]
    fn compiles_allow_entries() {
        const ANY: v1::Protocol = v1::Protocol::Unspecified;
        const TCP: v1::Protocol = v1::Protocol::Tcp;
        const UDP: v1::Protocol = v1::Protocol::Udp;
        let pair = ["10.0.0.2", "10.0.0.3"];
        let cases = [
            (
                "address pair, any protocol",
                Field::Src,
                vec![entry("10.0.0.2", "10.0.0.3", ANY, 0)],
                [[vec![range(&pair, &pair, &[])], vec![], vec![]], Default::default()],
            ),
            (
                "destination CIDR, TCP port",
                Field::Src,
                vec![entry("10.0.0.2", "10.1.0.0/16", TCP, 80)],
                [
                    [
                        vec![],
                        vec![],
                        vec![range(
                            &["10.0.0.2", "10.1.0.0"],
                            &["10.0.0.2", "10.1.255.255"],
                            &[[6, 0, 0, 0], [0, 80, 0, 0]],
                        )],
                    ],
                    Default::default(),
                ],
            ),
            (
                "UDP every port",
                Field::Src,
                vec![entry("10.0.0.2", "10.0.0.3", UDP, 0)],
                [[vec![], vec![range(&pair, &pair, &[[17, 0, 0, 0]])], vec![]], Default::default()],
            ),
            (
                "contained entries and duplicates are dropped",
                Field::Src,
                vec![
                    entry("10.0.0.2", "10.1.2.3", ANY, 0),
                    entry("10.0.0.2", "10.0.0.0/8", ANY, 0),
                    entry("10.0.0.2", "10.0.0.0/8", ANY, 0),
                    entry("10.0.0.2", "10.1.0.0/16", ANY, 0),
                ],
                [
                    [vec![range(&["10.0.0.2", "10.0.0.0"], &["10.0.0.2", "10.255.255.255"], &[])], vec![], vec![]],
                    Default::default(),
                ],
            ),
            (
                "a single source inside a source CIDR is dropped",
                Field::Dst,
                vec![
                    entry("10.1.2.3", "10.0.0.2", ANY, 0),
                    entry("10.0.0.0/8", "10.0.0.2", ANY, 0),
                    entry("10.1.2.3", "10.0.0.4", ANY, 0),
                ],
                [
                    [
                        vec![
                            range(&["10.0.0.0", "10.0.0.2"], &["10.255.255.255", "10.0.0.2"], &[]),
                            range(&["10.1.2.3", "10.0.0.4"], &["10.1.2.3", "10.0.0.4"], &[]),
                        ],
                        vec![],
                        vec![],
                    ],
                    Default::default(),
                ],
            ),
            (
                "source CIDR (ingress), kinds kept apart",
                Field::Dst,
                vec![entry("fd00::/64", "fd10::3", TCP, 443), entry("fd00::1", "fd10::3", ANY, 0)],
                [
                    Default::default(),
                    [
                        vec![range(&["fd00::1", "fd10::3"], &["fd00::1", "fd10::3"], &[])],
                        vec![],
                        vec![range(
                            &["fd00::", "fd10::3"],
                            &["fd00::ffff:ffff:ffff:ffff", "fd10::3"],
                            &[[6, 0, 0, 0], [1, 187, 0, 0]],
                        )],
                    ],
                ],
            ),
        ];
        for (name, side, entries, want) in cases {
            assert_eq!(compile_allow(&entries, side).unwrap(), want, "{name}");
        }
    }

    #[test]
    fn rejects_invalid_entries() {
        for (name, e) in [
            ("mixed families", entry("10.0.0.2", "fd10::3", v1::Protocol::Unspecified, 0)),
            ("no single address", entry("10.0.0.0/8", "10.1.0.0/16", v1::Protocol::Unspecified, 0)),
            ("restricted side is a CIDR", entry("10.0.0.0/8", "10.1.0.1", v1::Protocol::Unspecified, 0)),
            ("invalid address", entry("10.0.0", "10.0.0.3", v1::Protocol::Unspecified, 0)),
            ("invalid port", entry("10.0.0.2", "10.0.0.3", v1::Protocol::Tcp, 70000)),
            ("invalid protocol", v1::PolicyEntry { protocol: 99.into(), ..entry("::1", "::2", v1::Protocol::Tcp, 0) }),
        ] {
            assert!(compile_allow(&[e], Field::Src).is_err(), "{name}");
        }
    }

    #[test]
    fn splits_addresses() {
        let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let elements = |l: &[&str]| l.iter().map(|s| ip(s).into()).collect::<Vec<Element>>();
        assert_eq!(
            addresses(&list(&["10.0.0.3", "fd10::2", "10.0.0.2", "10.0.0.3"])).unwrap(),
            [elements(&["10.0.0.2", "10.0.0.3"]), elements(&["fd10::2"])]
        );
        assert_eq!(addresses(&[]).unwrap(), [vec![], vec![]]);
        assert!(addresses(&list(&["10.0.0.0/8"])).is_err());
    }

    #[test]
    fn pads_keys() {
        assert_eq!(port_key(7472), [0x1d, 0x30, 0, 0]);
        assert_eq!(proto_key(17), [17, 0, 0, 0]);
    }
}
