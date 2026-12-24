//! The maps, pinned by name. A changed type, size or flag needs a new
//! `MAPS_VERSION`, like a changed layout.

use atellar_datapath_abi::{
    Endpoint, FlowKey, FlowRecord, FlowState, Node, RemoteKey, RevKey, Route, SvcKey, SvcValue, Vrf,
};
use aya_ebpf::{
    bindings::BPF_F_NO_PREALLOC,
    btf_maps::{HashMap, LpmTrie, LruHashMap, RingBuf},
    macros::btf_map,
};

const NO_PREALLOC: usize = BPF_F_NO_PREALLOC as usize;

/// Key: host veth ifindex.
#[btf_map(name = "endpoints_local", pin_by_name)]
pub static ENDPOINTS_LOCAL: HashMap<u32, Endpoint, 16384, NO_PREALLOC> = HashMap::new();

/// Key: atl-tx or VRF device ifindex. Value: domain ID.
#[btf_map(name = "domains", pin_by_name)]
pub static DOMAINS: HashMap<u32, u32, 16384, NO_PREALLOC> = HashMap::new();

/// Key: namespace ID.
#[btf_map(name = "ns_vrf", pin_by_name)]
pub static NS_VRF: HashMap<u32, Vrf, 16384, NO_PREALLOC> = HashMap::new();

#[btf_map(name = "remote", pin_by_name)]
pub static REMOTE: LpmTrie<RemoteKey, Route, 262144> = LpmTrie::new();

/// Key: backbone IP in network order.
#[btf_map(name = "nodes", pin_by_name)]
pub static NODES: HashMap<u32, Node, 16384, NO_PREALLOC> = HashMap::new();

/// Key: cgroup ID. Value: domain ID.
#[btf_map(name = "cgroup_domain", pin_by_name)]
pub static CGROUP_DOMAIN: HashMap<u64, u32, 16384, NO_PREALLOC> = HashMap::new();

#[btf_map(name = "services", pin_by_name)]
pub static SERVICES: HashMap<SvcKey, SvcValue, 65536, NO_PREALLOC> = HashMap::new();

#[btf_map(name = "sock_rev", pin_by_name)]
pub static SOCK_REV: LruHashMap<RevKey, SvcValue, 65536> = LruHashMap::new();

#[btf_map(name = "flow_states", pin_by_name)]
pub static FLOW_STATES: LruHashMap<FlowKey, FlowState, 65536> = LruHashMap::new();

#[btf_map(name = "flows", pin_by_name)]
pub static FLOWS: RingBuf<FlowRecord, { 1 << 20 }> = RingBuf::new();
