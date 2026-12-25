//! Which public ports of containers the node opens.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;

use atellar_api::{system_time, v1};
use atellar_nft::PublicPort;

use crate::desired::Assignment;
use crate::network::protocol;

/// The public ports of containers that their namespaces may open, in the zones
/// of their domains. A new container and the one it replaces may both be there
/// for a while: the new one has the port, and the connections of the old one go
/// on.
pub fn ports<'a>(containers: impl Iterator<Item = &'a Assignment>, zones: &HashMap<u32, u16>) -> Vec<PublicPort> {
    let mut containers: Vec<_> = containers.collect();
    let age = |a: &Assignment| system_time(&a.container.meta.create_time);
    containers.sort_by_key(|a| Reverse((age(a), a.id())));
    let mut taken: Vec<&v1::PublicPort> = Vec::new();
    let mut ports = Vec::new();
    for a in containers {
        let Some(&zone) = a.domain().and_then(|d| zones.get(&d)) else { continue };
        let (own, status) = (&a.container.spec.public_ports, &a.container.status);
        for port in own.iter().filter(|p| a.namespace.may_open(p)) {
            if taken.iter().any(|t| t.overlaps(port)) {
                continue;
            }
            taken.push(port);
            let range = port.range();
            ports.extend([&status.ipv4, &status.ipv6].into_iter().filter_map(|addr| {
                Some(PublicPort {
                    zone,
                    addr: addr.parse::<IpAddr>().ok()?,
                    proto: protocol(port.protocol),
                    ports: *range.start() as u16..=*range.end() as u16,
                    target: port.target() as u16,
                })
            }));
        }
    }
    ports
}

/// The addresses of containers with public ports, by zone: only their
/// connections go on.
pub fn servers<'a>(
    containers: impl Iterator<Item = &'a Assignment>,
    zones: &HashMap<u32, u16>,
) -> HashSet<(u16, IpAddr)> {
    let addresses = |a: &Assignment| {
        let status = &a.container.status;
        [&status.ipv4, &status.ipv6].map(|addr| addr.parse().ok())
    };
    containers
        .filter_map(|a| Some((*zones.get(&a.domain()?)?, addresses(a))))
        .flat_map(|(zone, addresses)| addresses.into_iter().flatten().map(move |addr| (zone, addr)))
        .collect()
}

#[cfg(test)]
mod tests {
    use atellar_api::timestamp;

    use super::*;
    use crate::tests::{assignment, container};

    #[test]
    fn opens_what_the_namespace_may() {
        let port = |port, end_port, target_port| v1::PublicPort { port, end_port, target_port, ..Default::default() };
        let udp = |p: v1::PublicPort| v1::PublicPort { protocol: v1::Protocol::Udp.into(), ..p };
        let web = |name: &str, host: u8, age: u64, ports: Vec<v1::PublicPort>| {
            let mut a = assignment(container(name));
            a.container.meta.get_or_insert_default().create_time =
                timestamp(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1000 - age)).into();
            a.container.spec.get_or_insert_default().public_ports = ports;
            let status = a.container.status.get_or_insert_default();
            (status.ipv4, status.ipv6) = (format!("10.0.0.{host}"), String::new());
            a.namespace.public_ports = vec![port(80, 0, 0), port(1000, 9999, 0)];
            a
        };
        let containers = [
            web("old", 1, 9, vec![port(80, 0, 8080), port(2000, 2999, 0)]),
            web("new", 2, 1, vec![port(80, 0, 0), udp(port(1000, 0, 0)), port(9000, 10000, 0)]),
        ];
        let domain = containers[0].domain().unwrap();
        let got: Vec<_> = ports(containers.iter(), &HashMap::from([(domain, 5)]))
            .into_iter()
            .map(|p| (p.zone, p.addr.to_string(), p.ports, p.target))
            .collect();
        // Not those the namespace may not open, and port 80 of the old one is
        // that of the new one.
        assert_eq!(got, [(5, "10.0.0.2".into(), 80..=80, 80), (5, "10.0.0.1".into(), 2000..=2999, 2000)]);
        assert_eq!(ports(containers.iter(), &HashMap::new()), [], "the domain is not there yet");
        assert_eq!(servers(containers.iter(), &HashMap::from([(domain, 5)])).len(), 2);
    }
}
