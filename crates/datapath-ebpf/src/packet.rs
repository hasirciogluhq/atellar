//! Packet headers. Multi-byte fields are in network order.

use atellar_datapath_abi::{Addr, Mac};

pub const ETH_P_IP: u16 = 0x0800_u16.to_be();
pub const ETH_P_ARP: u16 = 0x0806_u16.to_be();
pub const ETH_P_IPV6: u16 = 0x86DD_u16.to_be();

pub const IPPROTO_TCP: u8 = 6;
pub const IPPROTO_UDP: u8 = 17;
pub const IPPROTO_ICMPV6: u8 = 58;

pub const ETH_LEN: usize = size_of::<Ethernet>();
pub const IPV4_LEN: usize = size_of::<Ipv4>();
pub const IPV6_LEN: usize = size_of::<Ipv6>();

#[repr(C)]
pub struct Ethernet {
    pub dst: Mac,
    pub src: Mac,
    pub proto: u16,
}

#[repr(C)]
pub struct Ipv4 {
    pub version_ihl: u8,
    pub tos: u8,
    pub tot_len: u16,
    pub id: u16,
    pub frag_off: u16,
    pub ttl: u8,
    pub protocol: u8,
    pub check: u16,
    pub saddr: u32,
    pub daddr: u32,
}

#[repr(C)]
pub struct Ipv6 {
    pub version_flow: [u8; 4],
    pub payload_len: u16,
    pub nexthdr: u8,
    pub hop_limit: u8,
    pub saddr: Addr,
    pub daddr: Addr,
}

#[repr(C)]
pub struct Udp {
    pub source: u16,
    pub dest: u16,
    pub len: u16,
    pub check: u16,
}

/// The Atellar header between the outer UDP header and the inner packet.
#[repr(C)]
pub struct Encap {
    pub magic: u16,
    pub version: u8,
    pub flags: u8,
    pub namespace_id: u32,
}

/// Everything the encapsulation puts between the Ethernet header and the inner packet.
#[repr(C)]
pub struct Outer {
    pub ip: Ipv4,
    pub udp: Udp,
    pub encap: Encap,
}
