/* Packet parsing into flow keys and flow record emission. */
#pragma once

#include "maps.h"

#define IPV6_EXT_MAX 4

struct ipv6_frag {
	__u8 nexthdr;
	__u8 reserved;
	__be16 frag_off;
	__be32 id;
};

/* parse_ip fills the addresses, protocol and ports of k from the IP packet at
 * off. It returns the offset of the L4 header, 0 for a non-first fragment
 * (no L4 header) and -1 for a malformed packet. IPv6 extension headers are
 * skipped so they cannot hide an ICMPv6 message. */
static __always_inline int parse_ip(struct __sk_buff *skb, __u32 off, bool v6, struct flow_key *k)
{
	__u8 proto;

	if (!v6) {
		struct iphdr ip;

		if (bpf_skb_load_bytes(skb, off, &ip, sizeof(ip)) || ip.version != 4 || ip.ihl < 5)
			return -1;
		addr_map4(k->saddr, ip.saddr);
		addr_map4(k->daddr, ip.daddr);
		k->proto = ip.protocol;
		if (ip.frag_off & bpf_htons(0x1fff))
			return 0;
		off += ip.ihl * 4;
	} else {
		struct ipv6hdr ip6;

		if (bpf_skb_load_bytes(skb, off, &ip6, sizeof(ip6)) || ip6.version != 6)
			return -1;
		__builtin_memcpy(k->saddr, &ip6.saddr, 16);
		__builtin_memcpy(k->daddr, &ip6.daddr, 16);
		proto = ip6.nexthdr;
		off += sizeof(ip6);
#pragma unroll
		for (int i = 0; i < IPV6_EXT_MAX; i++) {
			if (proto == IPPROTO_HOPOPTS || proto == IPPROTO_ROUTING || proto == IPPROTO_DSTOPTS) {
				struct ipv6_opt_hdr h;

				if (bpf_skb_load_bytes(skb, off, &h, sizeof(h)))
					return -1;
				proto = h.nexthdr;
				off += (h.hdrlen + 1) * 8;
			} else if (proto == IPPROTO_FRAGMENT) {
				struct ipv6_frag f;

				if (bpf_skb_load_bytes(skb, off, &f, sizeof(f)))
					return -1;
				proto = f.nexthdr;
				off += sizeof(f);
				if (f.frag_off & bpf_htons(0xfff8)) {
					k->proto = proto;
					return 0;
				}
			} else {
				break;
			}
		}
		k->proto = proto;
	}
	if (k->proto == IPPROTO_TCP || k->proto == IPPROTO_UDP) {
		if (bpf_skb_load_bytes(skb, off, &k->sport, 4))
			return -1;
	}
	return off;
}

static __always_inline void emit(enum flow_kind kind, enum reason reason, const struct flow_key *k,
				 __u32 namespace_id, __u64 now, __u64 start, __u64 packets, __u64 bytes)
{
	struct flow_record *r = bpf_ringbuf_reserve(&flows, sizeof(*r), 0);

	if (!r)
		return;
	r->time = now;
	r->start = start;
	r->packets = packets;
	r->bytes = bytes;
	r->ifindex = k->ifindex;
	r->namespace_id = namespace_id;
	__builtin_memcpy(r->saddr, k->saddr, 16);
	__builtin_memcpy(r->daddr, k->daddr, 16);
	r->sport = k->sport;
	r->dport = k->dport;
	r->proto = k->proto;
	r->kind = kind;
	r->reason = reason;
	r->_pad = 0;
	bpf_ringbuf_submit(r, 0);
}

static __always_inline int drop(struct __sk_buff *skb, enum reason reason, const struct flow_key *k,
				__u32 namespace_id)
{
	__u64 now = bpf_ktime_get_ns();

	emit(FLOW_DROP, reason, k, namespace_id, now, now, 1, skb->len);
	return TC_ACT_SHOT;
}
