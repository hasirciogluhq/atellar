use std::net::Ipv4Addr;

use anyhow::Result;
use atellar_endpoint::rtnl::Rtnl;
use nix::libc::RT_TABLE_MAIN;
use rtnetlink::RouteMessageBuilder;
use rtnetlink::packet_route::AddressFamily;
use rtnetlink::packet_route::route::{RouteAddress, RouteAttribute, RouteMessage, RouteProtocol};

/// Marks the backbone routes in the main table, so stale ones are found after
/// a restart.
const PROTOCOL: RouteProtocol = RouteProtocol::Other(0xa7);

/// A route to a peer's backbone IP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    pub to: Ipv4Addr,
    pub device: u32,
    /// The next hop on the underlay.
    pub via: Option<Ipv4Addr>,
    /// The node's backbone IP, so host processes (probes) talk backbone to
    /// backbone and pass the peer's WireGuard AllowedIPs.
    pub source: Option<Ipv4Addr>,
}

impl Route {
    pub fn message(&self) -> RouteMessage {
        let mut route = RouteMessageBuilder::<Ipv4Addr>::new()
            .destination_prefix(self.to, 32)
            .output_interface(self.device)
            .protocol(PROTOCOL);
        if let Some(via) = self.via {
            route = route.gateway(via);
        }
        if let Some(source) = self.source {
            route = route.pref_source(source);
        }
        route.build()
    }

    fn parse(message: &RouteMessage) -> Option<Self> {
        let mut route = Self { to: Ipv4Addr::UNSPECIFIED, device: 0, via: None, source: None };
        for attribute in &message.attributes {
            match attribute {
                RouteAttribute::Destination(RouteAddress::Inet(ip)) => route.to = *ip,
                RouteAttribute::Oif(index) => route.device = *index,
                RouteAttribute::Gateway(RouteAddress::Inet(ip)) => route.via = Some(*ip),
                RouteAttribute::PrefSource(RouteAddress::Inet(ip)) => route.source = Some(*ip),
                _ => {}
            }
        }
        (message.header.protocol == PROTOCOL && message.header.destination_prefix_length == 32).then_some(route)
    }
}

/// The backbone routes of the node.
pub async fn list(rtnl: &Rtnl) -> Result<Vec<Route>> {
    Ok(rtnl.routes(AddressFamily::Inet, RT_TABLE_MAIN.into()).await?.iter().filter_map(Route::parse).collect())
}

/// The device of a route without a next hop.
pub fn connected_device(route: &RouteMessage) -> Option<u32> {
    let is_next_hop = |a: &RouteAttribute| matches!(a, RouteAttribute::Gateway(_) | RouteAttribute::Via(_));
    if route.attributes.iter().any(is_next_hop) {
        return None;
    }
    route.attributes.iter().find_map(|a| if let RouteAttribute::Oif(index) = a { Some(*index) } else { None })
}

/// The routes to set, which differ from the existing ones, and the routes to
/// delete, whose destination is not wanted.
pub fn changes(wanted: &[Route], existing: &[Route]) -> (Vec<Route>, Vec<Route>) {
    let set = wanted.iter().filter(|r| !existing.contains(r)).copied().collect();
    let delete = existing.iter().filter(|r| !wanted.iter().any(|w| w.to == r.to)).copied().collect();
    (set, delete)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_changes() {
        let route = |last, device, via: &str| Route {
            to: Ipv4Addr::new(100, 64, 0, last),
            device,
            via: via.parse().ok(),
            source: Some(Ipv4Addr::new(100, 64, 0, 1)),
        };
        let direct = route(2, 5, "");
        for (name, wanted, existing, set, delete) in [
            ("same", vec![direct], vec![direct], vec![], vec![]),
            ("new", vec![direct], vec![], vec![2], vec![]),
            ("path changed", vec![route(2, 3, "10.0.0.2")], vec![direct], vec![2], vec![]),
            ("next hop changed", vec![route(2, 3, "10.0.0.3")], vec![route(2, 3, "10.0.0.2")], vec![2], vec![]),
            ("source changed", vec![direct], vec![Route { source: None, ..direct }], vec![2], vec![]),
            ("stale", vec![direct], vec![direct, route(3, 5, "")], vec![], vec![3]),
            ("all gone", vec![], vec![direct], vec![], vec![2]),
        ] {
            let (to_set, to_delete) = changes(&wanted, &existing);
            let last = |routes: Vec<Route>| routes.iter().map(|r| r.to.octets()[3]).collect::<Vec<_>>();
            assert_eq!((last(to_set), last(to_delete)), (set, delete), "{name}");
        }
    }

    #[test]
    fn messages_round_trip() {
        for via in [None, Some(Ipv4Addr::new(10, 0, 0, 2))] {
            let route = Route { to: Ipv4Addr::new(100, 64, 0, 2), device: 3, via, source: Some(Ipv4Addr::LOCALHOST) };
            assert_eq!(Route::parse(&route.message()), Some(route));
        }
    }
}
