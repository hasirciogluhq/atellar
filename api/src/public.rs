use std::fmt::{self, Display, Formatter};
use std::net::{IpAddr, Ipv6Addr};
use std::ops::RangeInclusive;

use crate::enum_name;
use crate::v1::{Namespace, Node, PublicPort};

impl PublicPort {
    /// The public ports; empty when the end is before the start.
    pub fn range(&self) -> RangeInclusive<i32> {
        self.port..=if self.end_port == 0 { self.port } else { self.end_port }
    }

    /// The container port of [`Self::port`].
    pub fn target(&self) -> i32 {
        if self.target_port == 0 { self.port } else { self.target_port }
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        let (a, b) = (self.range(), other.range());
        self.protocol == other.protocol && a.start() <= b.end() && b.start() <= a.end()
    }

    fn contains(&self, other: &Self) -> bool {
        let (a, b) = (self.range(), other.range());
        self.protocol == other.protocol && a.start() <= b.start() && b.end() <= a.end()
    }
}

/// As the CLI reads it: `80/tcp`, `8080:80/tcp`, `20000-20999/udp`.
impl Display for PublicPort {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.port)?;
        if self.end_port != 0 {
            write!(f, "-{}", self.end_port)?;
        } else if self.target() != self.port {
            write!(f, ":{}", self.target())?;
        }
        write!(f, "/{}", enum_name(self.protocol))
    }
}

impl Namespace {
    /// Whether an administrator allows its containers to open `port`.
    pub fn may_open(&self, port: &PublicPort) -> bool {
        self.public_ports.iter().any(|allowed| allowed.contains(port))
    }
}

impl Node {
    /// The label of the nodes that run containers with public ports.
    pub const PUBLIC_LABEL: &str = "atellar.io/public";

    pub fn has_public_label(&self) -> bool {
        self.meta.labels.get(Self::PUBLIC_LABEL).is_some_and(|v| v == "true")
    }

    /// Whether it runs containers with public ports: it has the label, and is not
    /// behind NAT.
    pub fn is_public(&self) -> bool {
        self.has_public_label() && !self.status.public_ip.is_empty()
    }

    /// The addresses its public ports are reached at: the one its Manager has
    /// reached and its global IPv6 addresses. Empty behind NAT.
    pub fn public_addresses(&self) -> Vec<String> {
        let Ok(reached) = self.status.public_ip.parse::<IpAddr>() else { return Vec::new() };
        let own = self.status.addresses.iter().filter_map(|a| a.split('/').next()?.parse::<Ipv6Addr>().ok());
        // 2000::/3
        let global = own.filter(|a| a.segments()[0] >> 13 == 1).map(IpAddr::V6).filter(|a| *a != reached);
        [reached].into_iter().chain(global).map(|a| a.to_string()).collect()
    }
}

#[cfg(test)]
mod tests {
    use crate::v1::{NodeStatus, Protocol};

    use super::*;

    fn port(port: i32, end_port: i32, target_port: i32, protocol: Protocol) -> PublicPort {
        PublicPort { port, end_port, target_port, protocol: protocol.into(), ..Default::default() }
    }

    #[test]
    fn ranges() {
        const TCP: Protocol = Protocol::Tcp;
        const UDP: Protocol = Protocol::Udp;
        for (a, b, overlaps, contains) in [
            (port(80, 0, 0, TCP), port(80, 0, 8080, TCP), true, true),
            (port(80, 0, 0, TCP), port(80, 0, 0, UDP), false, false),
            (port(80, 0, 0, TCP), port(81, 0, 0, TCP), false, false),
            (port(80, 90, 0, UDP), port(90, 0, 0, UDP), true, true),
            (port(80, 90, 0, UDP), port(90, 91, 0, UDP), true, false),
            (port(85, 0, 0, UDP), port(80, 90, 0, UDP), true, false),
            (port(80, 90, 0, UDP), port(91, 99, 0, UDP), false, false),
        ] {
            assert_eq!((a.overlaps(&b), b.overlaps(&a), a.contains(&b)), (overlaps, overlaps, contains), "{a} {b}");
            let ns = Namespace { public_ports: vec![port(1, 0, 0, TCP), a.clone()], ..Default::default() };
            assert_eq!(ns.may_open(&b), contains, "{a} {b}");
        }
        assert!(!Namespace::default().may_open(&port(80, 0, 0, TCP)));
        let text = [port(80, 0, 0, TCP), port(8080, 0, 80, TCP), port(20000, 20999, 0, UDP)].map(|p| p.to_string());
        assert_eq!(text, ["80/tcp", "8080:80/tcp", "20000-20999/udp"]);
    }

    #[test]
    fn addresses() {
        let node = |public_ip: &str, addresses: &[&str]| Node {
            status: NodeStatus {
                public_ip: public_ip.into(),
                addresses: addresses.iter().map(|a| (*a).to_owned()).collect(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };
        let own = ["10.0.0.5/24", "2001:db8::5/64", "fd00::5/64"];
        for (public, want) in
            [("", &[][..]), ("203.0.113.5", &["203.0.113.5", "2001:db8::5"]), ("2001:db8::5", &["2001:db8::5"])]
        {
            assert_eq!(node(public, &own).public_addresses(), want, "{public}");
        }
    }
}
