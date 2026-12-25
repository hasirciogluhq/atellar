//! Map layouts and constants shared by the eBPF programs and their loader.
//!
//! Changing a map key or value layout, a map type, size or flag requires bumping
//! [`MAPS_VERSION`]: a new agent then replaces the pinned maps with empty ones.
//! Fields named "network order" hold the bytes as they are on the wire.
#![no_std]

use core::net::{IpAddr, Ipv6Addr};

/// Layout version of the pinned maps.
pub const MAPS_VERSION: u32 = 1;

/// MAC of every host veth and atl-tx device. Decapsulated Default domain packets
/// are addressed to it when they re-enter the stack.
pub const HOST_MAC: [u8; 6] = [0x02, 0xa7, 0xe1, 0x00, 0x00, 0x01];

/// Set in the skb and ct mark of connections to public ports of containers, next
/// to the zone in the low 16 bits. A packet with nothing else in its mark follows
/// the host's routes.
pub const PUBLIC_MARK: u32 = 0x2_0000;

/// UDP port of encapsulated packets.
pub const ENCAP_PORT: u16 = 7472;
pub const ENCAP_MAGIC: u16 = 0xA7E1;
pub const ENCAP_VERSION: u8 = 1;
pub const ENCAP_FLAG_INNER_V6: u8 = 1;

/// [`Vrf`] flag: decapsulate through the stack (Default domain).
pub const NS_STACK: u8 = 1;

/// Bits of `domain_id` in front of the address in a `remote` prefix.
pub const REMOTE_DOMAIN_BITS: u32 = 32;

/// An IPv6 or IPv4-mapped address in network order, so one map serves both families.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Addr(pub [u32; 4]);

impl Addr {
    /// Maps an IPv4 address in network order.
    #[inline(always)]
    pub const fn v4(addr: u32) -> Self {
        Self([0, 0, 0xffff_u32.to_be(), addr])
    }
}

// Not derived: array comparisons become memcmp calls in eBPF.
impl PartialEq for Addr {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        let (a, b) = (&self.0, &other.0);
        (a[0] ^ b[0]) | (a[1] ^ b[1]) | (a[2] ^ b[2]) | (a[3] ^ b[3]) == 0
    }
}

impl Eq for Addr {}

impl From<IpAddr> for Addr {
    fn from(ip: IpAddr) -> Self {
        let ip = match ip {
            IpAddr::V4(ip) => ip.to_ipv6_mapped(),
            IpAddr::V6(ip) => ip,
        };
        let bits = ip.to_bits();
        Self([bits >> 96, bits >> 64, bits >> 32, bits].map(|w| (w as u32).to_be()))
    }
}

impl From<Addr> for Ipv6Addr {
    fn from(addr: Addr) -> Self {
        let [a, b, c, d] = addr.0.map(|w| u128::from(u32::from_be(w)));
        Ipv6Addr::from_bits(a << 96 | b << 64 | c << 32 | d)
    }
}

/// IPv4-mapped addresses become IPv4 ones.
impl From<Addr> for IpAddr {
    fn from(addr: Addr) -> Self {
        Ipv6Addr::from(addr).to_canonical()
    }
}

/// A MAC address in network order.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Mac(pub [u16; 3]);

impl Mac {
    #[inline(always)]
    pub const fn new(b: [u8; 6]) -> Self {
        Self([u16::from_ne_bytes([b[0], b[1]]), u16::from_ne_bytes([b[2], b[3]]), u16::from_ne_bytes([b[4], b[5]])])
    }

    #[inline(always)]
    pub const fn octets(self) -> [u8; 6] {
        let ([a, b], [c, d], [e, f]) = (self.0[0].to_ne_bytes(), self.0[1].to_ne_bytes(), self.0[2].to_ne_bytes());
        [a, b, c, d, e, f]
    }

    /// The link-local address of the MAC: fe80:: plus its EUI-64.
    #[inline(always)]
    pub const fn link_local(self) -> Addr {
        let [a, b, c, d, e, f] = self.octets();
        Addr([
            0xfe80_0000_u32.to_be(),
            0,
            u32::from_ne_bytes([a ^ 0x02, b, c, 0xff]),
            u32::from_ne_bytes([0xfe, d, e, f]),
        ])
    }
}

impl PartialEq for Mac {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        let (a, b) = (&self.0, &other.0);
        (a[0] ^ b[0]) | (a[1] ^ b[1]) | (a[2] ^ b[2]) == 0
    }
}

impl Eq for Mac {}

/// Type of a flow record. Not an enum, like [`Reason`] and [`Path`]: the pinned
/// maps can hold values of another agent version.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FlowKind(pub u8);

impl FlowKind {
    pub const START: Self = Self(1);
    /// Totals of a running flow, every 10 s.
    pub const UPDATE: Self = Self(2);
    pub const END: Self = Self(3);
    pub const DROP: Self = Self(4);
}

/// Why the data plane dropped a packet.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Reason(pub u8);

impl Reason {
    pub const NONE: Self = Self(0);
    /// Source address or MAC, or backbone source or interface not allowed.
    pub const SPOOF: Self = Self(1);
    /// Router advertisement, redirect or NDP for an unowned address.
    pub const NDP: Self = Self(2);
    /// DHCP server traffic from a container.
    pub const DHCP: Self = Self(3);
    /// No remote route, node or FIB result.
    pub const NO_ROUTE: Self = Self(4);
    /// The interface has no `endpoints_local` entry.
    pub const NO_ENDPOINT: Self = Self(5);
    /// The namespace has no `ns_vrf` entry.
    pub const NO_NAMESPACE: Self = Self(6);
    /// Malformed or unsupported packet.
    pub const INVALID: Self = Self(7);
    /// The container exceeded its bandwidth limit.
    pub const BANDWIDTH: Self = Self(8);
}

impl core::fmt::Display for Reason {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match *self {
            Self::NONE => "none",
            Self::SPOOF => "spoof",
            Self::NDP => "ndp",
            Self::DHCP => "dhcp",
            Self::NO_ROUTE => "no_route",
            Self::NO_ENDPOINT => "no_endpoint",
            Self::NO_NAMESPACE => "no_namespace",
            Self::INVALID => "invalid",
            Self::BANDWIDTH => "bandwidth",
            Self(other) => return write!(f, "reason({other})"),
        })
    }
}

/// How encapsulated packets reach a node.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Path(pub u8);

impl Path {
    /// L3 device, plain redirect.
    pub const WIREGUARD: Self = Self(1);
    /// Trusted underlay, redirect to the neighbor.
    pub const UNDERLAY: Self = Self(2);
}

/// Declares a map or record layout together with the size and offsets it must have.
macro_rules! layout {
    ($(#[$attr:meta])* $name:ident: $size:literal { $($(#[$field_attr:meta])* $field:ident: $ty:ty = $offset:literal,)+ }) => {
        $(#[$attr])*
        #[repr(C)]
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct $name {
            $($(#[$field_attr])* pub $field: $ty,)+
        }

        const _: () = {
            assert!(size_of::<$name>() == $size);
            assert!(0 $(+ size_of::<$ty>())+ == $size, "implicit padding is uninitialized memory for the verifier");
            $(assert!(core::mem::offset_of!($name, $field) == $offset);)+
        };

        // SAFETY: repr(C), only integers and no implicit padding (checked above).
        #[cfg(feature = "aya")]
        unsafe impl aya::Pod for $name {}
    };
}

layout! {
    /// Value of `endpoints_local`, keyed by the host veth ifindex.
    Endpoint: 56 {
        namespace_id: u32 = 0,
        /// Network order.
        ipv4: u32 = 4,
        ipv6: Addr = 8,
        mac: Mac = 24,
        _pad: [u8; 2] = 30,
        /// Bytes per second, 0 = unlimited.
        bandwidth: u64 = 32,
        /// Token bucket state, written by from_container.
        tokens: u64 = 40,
        t_last: u64 = 48,
    }
}

layout! {
    /// Value of `ns_vrf`, keyed by the namespace ID.
    Vrf: 8 {
        /// The domain's atl-tx device, a slave of its VRF.
        tx_ifindex: u32 = 0,
        /// Conntrack zone.
        zone: u16 = 4,
        flags: u8 = 6,
        _pad: u8 = 7,
    }
}

layout! {
    /// What a `remote` prefix covers. The trie key puts a `u32` prefix length in
    /// front, which counts [`REMOTE_DOMAIN_BITS`] plus the address bits.
    RemoteKey: 20 {
        domain_id: u32 = 0,
        addr: Addr = 4,
    }
}

layout! {
    /// Value of `remote`.
    Route: 8 {
        /// Backbone IP in network order.
        node: u32 = 0,
        namespace_id: u32 = 4,
    }
}

layout! {
    /// Value of `nodes`, keyed by the backbone IP in network order.
    Node: 8 {
        ingress_ifindex: u32 = 0,
        path: Path = 4,
        _pad: [u8; 3] = 5,
    }
}

layout! {
    /// Key of `services`. Slot 0 holds `count` and `local`; slots 1..=count hold
    /// the backends, the local ones first.
    SvcKey: 28 {
        domain_id: u32 = 0,
        addr: Addr = 4,
        /// Network order.
        port: u16 = 20,
        proto: u8 = 22,
        _pad: u8 = 23,
        slot: u32 = 24,
    }
}

layout! {
    /// Value of `services` and `sock_rev`.
    SvcValue: 24 {
        addr: Addr = 0,
        /// Network order.
        port: u16 = 16,
        count: u16 = 18,
        local: u16 = 20,
        _pad: u16 = 22,
    }
}

layout! {
    /// Key of `sock_rev`, which maps a socket's backend back to the service it asked for.
    RevKey: 32 {
        cookie: u64 = 0,
        addr: Addr = 8,
        /// Network order.
        port: u16 = 24,
        _pad: [u8; 6] = 26,
    }
}

layout! {
    /// Key of `flow_states`.
    FlowKey: 44 {
        ifindex: u32 = 0,
        saddr: Addr = 4,
        daddr: Addr = 20,
        /// Network order.
        sport: u16 = 36,
        /// Network order.
        dport: u16 = 38,
        proto: u8 = 40,
        _pad: [u8; 3] = 41,
    }
}

layout! {
    /// Value of `flow_states`.
    FlowState: 40 {
        start: u64 = 0,
        reported: u64 = 8,
        packets: u64 = 16,
        bytes: u64 = 24,
        closed: u8 = 32,
        _pad: [u8; 7] = 33,
    }
}

layout! {
    /// Record in the `flows` ring buffer.
    FlowRecord: 80 {
        /// CLOCK_MONOTONIC ns.
        time: u64 = 0,
        start: u64 = 8,
        packets: u64 = 16,
        bytes: u64 = 24,
        ifindex: u32 = 32,
        namespace_id: u32 = 36,
        saddr: Addr = 40,
        daddr: Addr = 56,
        /// Network order.
        sport: u16 = 72,
        /// Network order.
        dport: u16 = 74,
        proto: u8 = 76,
        kind: FlowKind = 77,
        reason: Reason = 78,
        _pad: u8 = 79,
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::string::ToString;

    use super::*;

    #[test]
    fn addresses_round_trip() {
        for (ip, octets) in [
            ("10.1.2.3", [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 10, 1, 2, 3]),
            ("fd00:1::7", [0xfd, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7]),
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            let addr = Addr::from(ip);
            assert_eq!(addr.0.map(u32::to_ne_bytes).concat(), octets, "{ip}");
            assert_eq!(IpAddr::from(addr), ip);
        }
        assert_eq!(Addr::v4(u32::from_ne_bytes([10, 1, 2, 3])), Addr::from(IpAddr::from([10, 1, 2, 3])));
    }

    #[test]
    fn mac_and_link_local() {
        let mac = Mac::new([0x02, 0xa7, 10, 0, 0, 5]);
        assert_eq!(mac.octets(), [0x02, 0xa7, 10, 0, 0, 5]);
        assert_ne!(mac, Mac::new([0x02, 0xa7, 10, 0, 0, 6]));
        assert_eq!(IpAddr::from(mac.link_local()).to_string(), "fe80::a7:aff:fe00:5");
    }

    #[test]
    fn reason_names() {
        for (reason, want) in [(Reason::SPOOF, "spoof"), (Reason::NO_ROUTE, "no_route"), (Reason(200), "reason(200)")] {
            assert_eq!(reason.to_string(), want);
        }
    }
}
