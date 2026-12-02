/* from_container: host veth ingress, i.e. everything a container sends. */
#include <linux/icmpv6.h>
#include <linux/if_arp.h>

#include "flow.h"

#define NSEC_PER_SEC 1000000000ULL
#define FLOW_REPORT_NS (10 * NSEC_PER_SEC)
/* Bucket depth: 100ms of rate, at least two 64KB GSO packets. */
#define BUCKET_NS (NSEC_PER_SEC / 10)
#define BUCKET_MIN (2 * 65536)
/* ICMPv6 types, linux/ndisc.h is not a uapi header. */
#define ICMP6_ROUTER_ADVERT 134
#define ICMP6_NEIGHBOR_ADVERT 136
#define ICMP6_REDIRECT 137
#define TCP_FIN 0x01
#define TCP_SYN 0x02
#define TCP_RST 0x04

char __license[] SEC("license") = "Dual BSD/GPL";

/* Ring buffers carry no value type, so this puts flow_record into BTF for bpf2go. */
const struct flow_record *flow_record_btf __attribute__((unused));

static __always_inline bool mac_eq(const __u8 *a, const __u8 *b)
{
	return ((*(const __u32 *)a ^ *(const __u32 *)b) | (*(const __u16 *)(a + 4) ^ *(const __u16 *)(b + 4))) == 0;
}

/* The container's link-local address: fe80:: plus the EUI-64 of its MAC. */
static __always_inline bool link_local(const __u8 *a, const __u8 *mac)
{
	__u8 ll[16] __attribute__((aligned(4))) = {
		0xfe, 0x80, 0, 0, 0, 0, 0, 0,
		mac[0] ^ 0x02, mac[1], mac[2], 0xff, 0xfe, mac[3], mac[4], mac[5],
	};

	return addr_eq(a, ll);
}

static __always_inline bool owned6(const __u8 *a, const struct endpoint *ep)
{
	return addr_eq(a, ep->ipv6) || link_local(a, ep->mac);
}

/* icmp6_allowed rejects router advertisements, redirects and neighbor
 * advertisements for addresses the container does not own. */
static __always_inline bool icmp6_allowed(struct __sk_buff *skb, int l4, const struct endpoint *ep)
{
	struct {
		struct icmp6hdr hdr;
		__u8 target[16];
	} m __attribute__((aligned(4)));

	if (bpf_skb_load_bytes(skb, l4, &m.hdr, sizeof(m.hdr)))
		return false;
	switch (m.hdr.icmp6_type) {
	case ICMP6_ROUTER_ADVERT:
	case ICMP6_REDIRECT:
		return false;
	case ICMP6_NEIGHBOR_ADVERT:
		if (bpf_skb_load_bytes(skb, l4 + sizeof(m.hdr), m.target, sizeof(m.target)))
			return false;
		return owned6(m.target, ep);
	}
	return true;
}

/* police is a token bucket per container; races between CPUs only make it
 * slightly inexact. */
static __always_inline bool police(struct __sk_buff *skb, struct endpoint *ep)
{
	__u64 now = bpf_ktime_get_ns();
	__u64 elapsed = now - ep->t_last;
	__u64 depth = ep->bandwidth * BUCKET_NS / NSEC_PER_SEC;
	__u64 tokens;

	if (depth < BUCKET_MIN)
		depth = BUCKET_MIN;
	/* After a second of silence (or on the first packet) the bucket is full;
	 * the cap also keeps the multiplication from overflowing. */
	tokens = elapsed > NSEC_PER_SEC ? depth : ep->tokens + elapsed * ep->bandwidth / NSEC_PER_SEC;
	if (tokens > depth)
		tokens = depth;
	ep->t_last = now;
	if (tokens < skb->len) {
		ep->tokens = tokens;
		return false;
	}
	ep->tokens = tokens - skb->len;
	return true;
}

/* track keeps per-flow totals and emits start, periodic update and end records. */
static __always_inline void track(struct __sk_buff *skb, const struct flow_key *k, __u32 namespace_id, __u8 tcp_flags)
{
	__u64 now = bpf_ktime_get_ns();
	__u64 packets = skb->gso_segs ?: 1;
	struct flow_state *f = bpf_map_lookup_elem(&flow_states, k);

	if (!f || (f->closed && (tcp_flags & TCP_SYN))) {
		struct flow_state n = { .start = now, .reported = now, .packets = packets, .bytes = skb->len };

		bpf_map_update_elem(&flow_states, k, &n, BPF_ANY);
		emit(FLOW_START, REASON_NONE, k, namespace_id, now, now, packets, skb->len);
		return;
	}
	__sync_fetch_and_add(&f->packets, packets);
	__sync_fetch_and_add(&f->bytes, skb->len);
	if (f->closed)
		return;
	if (tcp_flags & (TCP_FIN | TCP_RST)) {
		f->closed = 1;
		emit(FLOW_END, REASON_NONE, k, namespace_id, now, f->start, f->packets, f->bytes);
	} else if (now - f->reported >= FLOW_REPORT_NS) {
		f->reported = now;
		emit(FLOW_UPDATE, REASON_NONE, k, namespace_id, now, f->start, f->packets, f->bytes);
	}
}

SEC("tc")
int from_container(struct __sk_buff *skb)
{
	struct flow_key k = { .ifindex = skb->ifindex };
	struct endpoint *ep = bpf_map_lookup_elem(&endpoints_local, &k.ifindex);
	/* Aligned copies: the verifier rejects unaligned stack loads. */
	__u8 mac[8] __attribute__((aligned(4)));
	__be16 proto;
	struct vrf *vrf;
	__u8 tcp_flags = 0;
	__u32 ns;
	bool v6;
	int l4;

	if (!ep)
		return drop(skb, REASON_NO_ENDPOINT, &k, 0);
	ns = ep->namespace_id;
	if (bpf_skb_load_bytes(skb, ETH_ALEN, mac, ETH_ALEN) || bpf_skb_load_bytes(skb, 2 * ETH_ALEN, &proto, 2))
		return drop(skb, REASON_INVALID, &k, ns);
	if (!mac_eq(mac, ep->mac))
		return drop(skb, REASON_SPOOF, &k, ns);

	switch (proto) {
	case bpf_htons(ETH_P_ARP): {
		/* Only the container's own sender MAC and IPv4 address. */
		__u32 spa;

		if (bpf_skb_load_bytes(skb, ETH_HLEN + sizeof(struct arphdr), mac, ETH_ALEN) ||
		    bpf_skb_load_bytes(skb, ETH_HLEN + sizeof(struct arphdr) + ETH_ALEN, &spa, 4))
			return drop(skb, REASON_INVALID, &k, ns);
		if (!mac_eq(mac, ep->mac) || spa != *(__u32 *)ep->ipv4)
			return drop(skb, REASON_SPOOF, &k, ns);
		return TC_ACT_OK;
	}
	case bpf_htons(ETH_P_IP):
		v6 = false;
		break;
	case bpf_htons(ETH_P_IPV6):
		v6 = true;
		break;
	default:
		return drop(skb, REASON_INVALID, &k, ns);
	}

	l4 = parse_ip(skb, ETH_HLEN, v6, &k);
	if (l4 < 0)
		return drop(skb, REASON_INVALID, &k, ns);
	if (!v6) {
		if (*(__u32 *)&k.saddr[12] != *(__u32 *)ep->ipv4)
			return drop(skb, REASON_SPOOF, &k, ns);
		if (k.proto == IPPROTO_UDP && k.sport == bpf_htons(67))
			return drop(skb, REASON_DHCP, &k, ns);
	} else if (addr_eq(k.saddr, ep->ipv6)) {
		if (k.proto == IPPROTO_ICMPV6 && l4 && !icmp6_allowed(skb, l4, ep))
			return drop(skb, REASON_NDP, &k, ns);
		if (k.proto == IPPROTO_UDP && k.sport == bpf_htons(547))
			return drop(skb, REASON_DHCP, &k, ns);
	} else if (link_local(k.saddr, ep->mac) && k.proto == IPPROTO_ICMPV6) {
		/* The link-local address is only for NDP. */
		if (l4 && !icmp6_allowed(skb, l4, ep))
			return drop(skb, REASON_NDP, &k, ns);
	} else {
		return drop(skb, REASON_SPOOF, &k, ns);
	}

	vrf = bpf_map_lookup_elem(&ns_vrf, &ns);
	if (!vrf)
		return drop(skb, REASON_NO_NAMESPACE, &k, ns);
	if (ep->bandwidth && !police(skb, ep))
		return drop(skb, REASON_BANDWIDTH, &k, ns);
	if (k.proto == IPPROTO_TCP && l4)
		bpf_skb_load_bytes(skb, l4 + 13, &tcp_flags, 1);
	track(skb, &k, ns, tcp_flags);
	skb->mark = vrf->zone;
	return TC_ACT_OK;
}
