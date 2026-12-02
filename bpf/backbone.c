/* to_remote (atl-tx egress) encapsulates traffic for other nodes;
 * from_underlay and from_wireguard (backbone ingress) decapsulate it. */
#include <linux/udp.h>

#include "flow.h"

#define AF_INET 2
#define AF_INET6 10
#define LOOPBACK_IFINDEX 1

struct outer {
	struct iphdr ip;
	struct udphdr udp;
	struct encap_hdr encap;
};

#define ENCAP_LEN ((int)sizeof(struct outer))
#define IPV6_GROWTH ((int)(sizeof(struct ipv6hdr) - sizeof(struct iphdr)))

char __license[] SEC("license") = "Dual BSD/GPL";

/* This node's backbone IP (network byte order), set at load time. */
volatile const __be32 backbone_ip;

static __always_inline __u16 csum_fold(__u32 sum)
{
	sum = (sum & 0xffff) + (sum >> 16);
	sum = (sum & 0xffff) + (sum >> 16);
	return ~sum;
}

static __always_inline __u16 ip_csum(const struct iphdr *ip)
{
	const __u16 *w = (const __u16 *)ip;
	__u32 sum = 0;

#pragma unroll
	for (int i = 0; i < (int)sizeof(*ip) / 2; i++)
		sum += w[i];
	return csum_fold(sum);
}

SEC("tc")
int to_remote(struct __sk_buff *skb)
{
	struct flow_key k = { .ifindex = skb->ifindex };
	bool v6 = skb->protocol == bpf_htons(ETH_P_IPV6);
	struct remote_key rk = { .prefixlen = 32 + 128 };
	struct bpf_fib_lookup fib = {};
	struct outer o = {};
	struct route *r;
	struct node *n;
	__u32 *domain;
	__be16 proto;
	__u32 hash;
	long rc;

	if (!v6 && skb->protocol != bpf_htons(ETH_P_IP))
		return drop(skb, REASON_INVALID, &k, 0);
	if (parse_ip(skb, ETH_HLEN, v6, &k) < 0)
		return drop(skb, REASON_INVALID, &k, 0);
	domain = bpf_map_lookup_elem(&domains, &k.ifindex);
	if (!domain)
		return drop(skb, REASON_NO_ROUTE, &k, 0);
	rk.domain_id = *domain;
	__builtin_memcpy(rk.addr, k.daddr, 16);
	r = bpf_map_lookup_elem(&remote, &rk);
	if (!r)
		return drop(skb, REASON_NO_ROUTE, &k, 0);
	n = bpf_map_lookup_elem(&nodes, r->node);
	if (!n)
		return drop(skb, REASON_NO_ROUTE, &k, r->namespace_id);

	hash = bpf_get_hash_recalc(skb);
	/* The container MTU leaves room for the outer headers, so GSO segments keep their size. */
	if (bpf_skb_adjust_room(skb, ENCAP_LEN, BPF_ADJ_ROOM_MAC,
				BPF_F_ADJ_ROOM_FIXED_GSO | BPF_F_ADJ_ROOM_ENCAP_L3_IPV4 | BPF_F_ADJ_ROOM_ENCAP_L4_UDP))
		return drop(skb, REASON_INVALID, &k, r->namespace_id);

	o.ip.version = 4;
	o.ip.ihl = 5;
	o.ip.tot_len = bpf_htons(skb->len - ETH_HLEN);
	o.ip.frag_off = bpf_htons(0x4000); /* DF */
	o.ip.ttl = 64;
	o.ip.protocol = IPPROTO_UDP;
	o.ip.saddr = backbone_ip;
	o.ip.daddr = *(__be32 *)r->node;
	o.ip.check = ip_csum(&o.ip);
	o.udp.source = bpf_htons(0x8000 | (hash & 0x7fff));
	o.udp.dest = bpf_htons(ENCAP_PORT);
	o.udp.len = bpf_htons(skb->len - ETH_HLEN - sizeof(struct iphdr));
	o.encap.magic = bpf_htons(ENCAP_MAGIC);
	o.encap.version = ENCAP_VERSION;
	o.encap.flags = v6 ? ENCAP_FLAG_INNER_V6 : 0;
	o.encap.namespace_id = bpf_htonl(r->namespace_id);
	proto = bpf_htons(ETH_P_IP);
	if (bpf_skb_store_bytes(skb, 2 * ETH_ALEN, &proto, sizeof(proto), 0) ||
	    bpf_skb_store_bytes(skb, ETH_HLEN, &o, sizeof(o), 0))
		return drop(skb, REASON_INVALID, &k, r->namespace_id);

	/* Main table lookup: atl-tx is a VRF slave and would select the VRF's
	 * table, loopback never is one. */
	fib.family = AF_INET;
	fib.ifindex = LOOPBACK_IFINDEX;
	fib.ipv4_src = o.ip.saddr;
	fib.ipv4_dst = o.ip.daddr;
	rc = bpf_fib_lookup(skb, &fib, sizeof(fib), 0);
	if (rc != BPF_FIB_LKUP_RET_SUCCESS && rc != BPF_FIB_LKUP_RET_NO_NEIGH)
		return drop(skb, REASON_NO_ROUTE, &k, r->namespace_id);
	if (n->path == PATH_UNDERLAY) {
		struct bpf_redir_neigh nh = { .nh_family = AF_INET, .ipv4_nh = fib.ipv4_dst };

		return bpf_redirect_neigh(fib.ifindex, &nh, sizeof(nh), 0);
	}
	return bpf_redirect(fib.ifindex, 0);
}

/* from_backbone decapsulates Atellar packets arriving on a backbone device
 * whose frames start with l2 bytes of link-layer header (14 or 0) and passes
 * everything else. */
static __always_inline int from_backbone(struct __sk_buff *skb, __u32 l2)
{
	struct flow_key k = { .ifindex = skb->ingress_ifindex };
	struct ethhdr eth = { .h_dest = HOST_MAC };
	struct bpf_fib_lookup fib = {};
	struct bpf_redir_neigh nh = {};
	struct vrf *vrf;
	struct node *n;
	struct outer o;
	__u32 ns;
	bool v6;
	long rc;

	if (skb->protocol != bpf_htons(ETH_P_IP) || bpf_skb_load_bytes(skb, l2, &o, sizeof(o)) ||
	    o.ip.protocol != IPPROTO_UDP || o.udp.dest != bpf_htons(ENCAP_PORT))
		return TC_ACT_OK;
	k.proto = IPPROTO_UDP;
	k.sport = o.udp.source;
	k.dport = o.udp.dest;
	addr_map4(k.saddr, o.ip.saddr);
	addr_map4(k.daddr, o.ip.daddr);
	/* Cryptokey routing proves the source on WireGuard; on an underlay only
	 * trusted peers are configured to arrive there. */
	n = bpf_map_lookup_elem(&nodes, &o.ip.saddr);
	if (!n || n->ingress_ifindex != skb->ingress_ifindex)
		return drop(skb, REASON_SPOOF, &k, 0);
	if (o.ip.ihl != 5 || (o.ip.frag_off & bpf_htons(0x3fff)) || o.encap.magic != bpf_htons(ENCAP_MAGIC) ||
	    o.encap.version != ENCAP_VERSION)
		return drop(skb, REASON_INVALID, &k, 0);
	ns = bpf_ntohl(o.encap.namespace_id);
	vrf = bpf_map_lookup_elem(&ns_vrf, &ns);
	if (!vrf)
		return drop(skb, REASON_NO_NAMESPACE, &k, ns);

	/* 5.10 has no BPF_F_ADJ_ROOM_DECAP_L3_IPV6, so skb->protocol is switched
	 * by bpf_skb_change_proto, whose 20 inserted bytes are removed with the
	 * outer headers. */
	v6 = o.encap.flags & ENCAP_FLAG_INNER_V6;
	if (v6) {
		if (bpf_skb_change_proto(skb, bpf_htons(ETH_P_IPV6), 0) ||
		    bpf_skb_adjust_room(skb, -(ENCAP_LEN + IPV6_GROWTH), BPF_ADJ_ROOM_MAC, 0))
			return drop(skb, REASON_INVALID, &k, ns);
	} else if (bpf_skb_adjust_room(skb, -ENCAP_LEN, BPF_ADJ_ROOM_MAC, 0)) {
		return drop(skb, REASON_INVALID, &k, ns);
	}
	/* Both redirects below need an Ethernet header; WireGuard frames have none. */
	if (!l2 && bpf_skb_change_head(skb, ETH_HLEN, 0))
		return drop(skb, REASON_INVALID, &k, ns);
	eth.h_proto = v6 ? bpf_htons(ETH_P_IPV6) : bpf_htons(ETH_P_IP);
	if (bpf_skb_store_bytes(skb, 0, &eth, sizeof(eth), 0))
		return drop(skb, REASON_INVALID, &k, ns);
	__builtin_memset(&k, 0, sizeof(k));
	k.ifindex = skb->ingress_ifindex;
	if (parse_ip(skb, ETH_HLEN, v6, &k) < 0)
		return drop(skb, REASON_INVALID, &k, ns);

	if (vrf->flags & NS_STACK) {
		/* Re-enter the stack on the VRF slave so conntrack and policy see the
		 * packet; the destination MAC is atl-tx's own. */
		skb->mark = vrf->zone;
		return bpf_redirect(vrf->tx_ifindex, BPF_F_INGRESS);
	}

	/* Private fast path: a lookup from a VRF slave uses the VRF's table. */
	fib.ifindex = vrf->tx_ifindex;
	if (v6) {
		fib.family = AF_INET6;
		__builtin_memcpy(fib.ipv6_src, k.saddr, 16);
		__builtin_memcpy(fib.ipv6_dst, k.daddr, 16);
	} else {
		fib.family = AF_INET;
		fib.ipv4_src = *(__be32 *)&k.saddr[12];
		fib.ipv4_dst = *(__be32 *)&k.daddr[12];
	}
	rc = bpf_fib_lookup(skb, &fib, sizeof(fib), 0);
	if (rc != BPF_FIB_LKUP_RET_SUCCESS && rc != BPF_FIB_LKUP_RET_NO_NEIGH)
		return drop(skb, REASON_NO_ROUTE, &k, ns);
	nh.nh_family = fib.family;
	__builtin_memcpy(nh.ipv6_nh, fib.ipv6_dst, 16);
	return bpf_redirect_neigh(fib.ifindex, &nh, sizeof(nh), 0);
}

SEC("tc")
int from_underlay(struct __sk_buff *skb)
{
	return from_backbone(skb, ETH_HLEN);
}

SEC("tc")
int from_wireguard(struct __sk_buff *skb)
{
	return from_backbone(skb, 0);
}
