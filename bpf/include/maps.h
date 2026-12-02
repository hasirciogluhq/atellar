/* Shared definitions of the Atellar data plane: constants, map layouts and maps.
 * Changing a map key or value layout requires bumping mapsVersion in
 * internal/network/datapath, so a new agent recreates the pinned maps. */
#pragma once

#include <linux/bpf.h>
#include <linux/if_ether.h>
#include <linux/in.h>
#include <linux/ip.h>
#include <linux/ipv6.h>
#include <linux/pkt_cls.h>
#include <stdbool.h>
#include <bpf/bpf_endian.h>
#include <bpf/bpf_helpers.h>

#define ENCAP_PORT 7472
#define ENCAP_MAGIC 0xA7E1
#define ENCAP_VERSION 1
#define ENCAP_FLAG_INNER_V6 1

/* Every host veth and atl-tx device uses this MAC. */
#define HOST_MAC {0x02, 0xa7, 0xe1, 0x00, 0x00, 0x01}

/* ns_vrf flag: decapsulate through the stack (Default domain). */
#define NS_STACK 1

struct encap_hdr {
	__be16 magic;
	__u8 version;
	__u8 flags;
	__be32 namespace_id;
};

/* Packed enums keep the record fields one byte wide and give bpf2go their names. */
enum __attribute__((packed)) reason {
	REASON_NONE,
	REASON_SPOOF,         /* source address/MAC, or backbone source/interface not allowed */
	REASON_NDP,           /* router advertisement, redirect or NDP for an unowned address */
	REASON_DHCP,          /* DHCP server traffic from a container */
	REASON_NO_ROUTE,      /* no remote route, node or FIB result */
	REASON_NO_ENDPOINT,   /* interface has no endpoints_local entry */
	REASON_NO_NAMESPACE,  /* namespace has no ns_vrf entry */
	REASON_INVALID,       /* malformed or unsupported packet */
	REASON_BANDWIDTH,     /* container exceeded its bandwidth limit */
};

enum __attribute__((packed)) flow_kind {
	FLOW_START = 1,
	FLOW_UPDATE,  /* periodic totals of a running flow */
	FLOW_END,
	FLOW_DROP,
};

enum __attribute__((packed)) path_type {
	PATH_WIREGUARD = 1,  /* L3 device, plain bpf_redirect */
	PATH_UNDERLAY,       /* trusted underlay, bpf_redirect_neigh */
};

struct endpoint {
	__u32 namespace_id;
	__u8 ipv4[4];
	__u8 ipv6[16];
	__u8 mac[6];
	__u8 _pad[2];
	__u64 bandwidth;  /* bytes per second, 0 = unlimited */
	/* Token bucket state, written by from_container. */
	__u64 tokens;
	__u64 t_last;
};

struct vrf {
	__u32 tx_ifindex;  /* the domain's atl-tx device, a slave of its VRF */
	__u16 zone;
	__u8 flags;
	__u8 _pad;
};

/* IPv4 addresses are stored IPv4-mapped, so one trie serves both families;
 * prefixlen counts the 32 bits of domain_id plus the address bits. */
struct remote_key {
	__u32 prefixlen;
	__u32 domain_id;
	__u8 addr[16];
};

struct route {
	__u8 node[4];  /* backbone IP */
	__u32 namespace_id;
};

struct node {
	__u32 ingress_ifindex;
	enum path_type path;
	__u8 _pad[3];
};

/* Slot 0 holds count and local; slots 1..count hold the backends, the local
 * ones first. Addresses are IPv4-mapped for IPv4. */
struct svc_key {
	__u32 domain_id;
	__u8 addr[16];
	__be16 port;
	__u8 proto;
	__u8 _pad;
	__u32 slot;
};

struct svc_value {
	__u8 addr[16];
	__be16 port;
	__u16 count;
	__u16 local;
	__u16 _pad;
};

/* sock_rev maps a socket's backend back to the service it asked for. */
struct rev_key {
	__u64 cookie;
	__u8 addr[16];
	__be16 port;
	__u8 _pad[6];
};

struct flow_key {
	__u32 ifindex;
	__u8 saddr[16];
	__u8 daddr[16];
	__be16 sport;
	__be16 dport;
	__u8 proto;
	__u8 _pad[3];
};

struct flow_state {
	__u64 start;
	__u64 reported;
	__u64 packets;
	__u64 bytes;
	__u8 closed;
	__u8 _pad[7];
};

struct flow_record {
	__u64 time;  /* CLOCK_MONOTONIC ns */
	__u64 start;
	__u64 packets;
	__u64 bytes;
	__u32 ifindex;
	__u32 namespace_id;
	__u8 saddr[16];
	__u8 daddr[16];
	__be16 sport;
	__be16 dport;
	__u8 proto;
	enum flow_kind kind;
	enum reason reason;
	__u8 _pad;
};

#define PINNED(type_, key_, value_, entries_, flags_) \
	__uint(type, type_);                          \
	__type(key, key_);                            \
	__type(value, value_);                        \
	__uint(max_entries, entries_);                \
	__uint(map_flags, flags_);                    \
	__uint(pinning, LIBBPF_PIN_BY_NAME)

/* Key: host veth ifindex. */
struct {
	PINNED(BPF_MAP_TYPE_HASH, __u32, struct endpoint, 16384, BPF_F_NO_PREALLOC);
} endpoints_local SEC(".maps");

/* Key: atl-tx or VRF device ifindex. Value: domain_id. */
struct {
	PINNED(BPF_MAP_TYPE_HASH, __u32, __u32, 16384, BPF_F_NO_PREALLOC);
} domains SEC(".maps");

/* Key: namespace_id. */
struct {
	PINNED(BPF_MAP_TYPE_HASH, __u32, struct vrf, 16384, BPF_F_NO_PREALLOC);
} ns_vrf SEC(".maps");

struct {
	PINNED(BPF_MAP_TYPE_LPM_TRIE, struct remote_key, struct route, 262144, BPF_F_NO_PREALLOC);
} remote SEC(".maps");

/* Key: backbone IP. */
struct {
	PINNED(BPF_MAP_TYPE_HASH, __u32, struct node, 16384, BPF_F_NO_PREALLOC);
} nodes SEC(".maps");

/* Key: cgroup id. Value: domain_id. */
struct {
	PINNED(BPF_MAP_TYPE_HASH, __u64, __u32, 16384, BPF_F_NO_PREALLOC);
} cgroup_domain SEC(".maps");

struct {
	PINNED(BPF_MAP_TYPE_HASH, struct svc_key, struct svc_value, 65536, BPF_F_NO_PREALLOC);
} services SEC(".maps");

struct {
	PINNED(BPF_MAP_TYPE_LRU_HASH, struct rev_key, struct svc_value, 65536, 0);
} sock_rev SEC(".maps");

struct {
	PINNED(BPF_MAP_TYPE_LRU_HASH, struct flow_key, struct flow_state, 65536, 0);
} flow_states SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_RINGBUF);
	__uint(max_entries, 1 << 20);
	__uint(pinning, LIBBPF_PIN_BY_NAME);
} flows SEC(".maps");

static __always_inline bool addr_eq(const void *a, const void *b)
{
	const __u32 *x = a, *y = b;

	return ((x[0] ^ y[0]) | (x[1] ^ y[1]) | (x[2] ^ y[2]) | (x[3] ^ y[3])) == 0;
}

static __always_inline void addr_map4(__u8 *dst, __be32 v4)
{
	__u32 *w = (__u32 *)dst;

	w[0] = 0;
	w[1] = 0;
	w[2] = bpf_htonl(0x0000ffff);
	w[3] = v4;
}
