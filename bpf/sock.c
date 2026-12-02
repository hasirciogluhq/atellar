/* Socket load balancing: cgroup hooks rewrite a ServiceIP to a backend when a
 * socket connects or sends, and back when it reads the peer address. */
#include "maps.h"

char __license[] SEC("license") = "Dual BSD/GPL";

/* sock_domain returns the caller's routing domain: its container cgroup, or
 * the VRF the socket is bound to (host processes). 0 means none. */
static __always_inline __u32 sock_domain(struct bpf_sock_addr *ctx)
{
	__u64 cgroup = bpf_get_current_cgroup_id();
	__u32 *domain = bpf_map_lookup_elem(&cgroup_domain, &cgroup);
	__u32 ifindex;

	if (domain)
		return *domain;
	ifindex = ctx->sk->bound_dev_if;
	domain = bpf_map_lookup_elem(&domains, &ifindex);
	return domain ? *domain : 0;
}

static __always_inline void read_addr(struct bpf_sock_addr *ctx, bool v6, __u8 *addr)
{
	__u32 *w = (__u32 *)addr;

	if (!v6) {
		addr_map4(addr, ctx->user_ip4);
		return;
	}
	w[0] = ctx->user_ip6[0];
	w[1] = ctx->user_ip6[1];
	w[2] = ctx->user_ip6[2];
	w[3] = ctx->user_ip6[3];
}

static __always_inline void write_addr(struct bpf_sock_addr *ctx, bool v6, const struct svc_value *v)
{
	const __u32 *w = (const __u32 *)v->addr;

	if (!v6) {
		ctx->user_ip4 = w[3];
	} else {
		ctx->user_ip6[0] = w[0];
		ctx->user_ip6[1] = w[1];
		ctx->user_ip6[2] = w[2];
		ctx->user_ip6[3] = w[3];
	}
	ctx->user_port = v->port;
}

/* balance picks a random backend, local ones if there are any, and remembers
 * the service for the socket's reverse translation. */
static __always_inline int balance(struct bpf_sock_addr *ctx, bool v6)
{
	struct svc_key key = { .port = ctx->user_port, .proto = ctx->protocol };
	struct svc_value *svc, *backend;
	struct svc_value service = {};
	struct rev_key rev = {};
	__u32 n;

	key.domain_id = sock_domain(ctx);
	if (!key.domain_id)
		return 1;
	read_addr(ctx, v6, key.addr);
	svc = bpf_map_lookup_elem(&services, &key);
	if (!svc || !svc->count)
		return 1;
	n = svc->local ?: svc->count;
	key.slot = 1 + bpf_get_prandom_u32() % n;
	backend = bpf_map_lookup_elem(&services, &key);
	if (!backend)
		return 1;

	rev.cookie = bpf_get_socket_cookie(ctx);
	__builtin_memcpy(rev.addr, backend->addr, 16);
	rev.port = backend->port;
	__builtin_memcpy(service.addr, key.addr, 16);
	service.port = key.port;
	bpf_map_update_elem(&sock_rev, &rev, &service, BPF_ANY);
	write_addr(ctx, v6, backend);
	return 1;
}

static __always_inline int reverse(struct bpf_sock_addr *ctx, bool v6)
{
	struct rev_key rev = { .cookie = bpf_get_socket_cookie(ctx), .port = ctx->user_port };
	struct svc_value *service;

	read_addr(ctx, v6, rev.addr);
	service = bpf_map_lookup_elem(&sock_rev, &rev);
	if (service)
		write_addr(ctx, v6, service);
	return 1;
}

SEC("cgroup/connect4")
int connect4(struct bpf_sock_addr *ctx) { return balance(ctx, false); }

SEC("cgroup/connect6")
int connect6(struct bpf_sock_addr *ctx) { return balance(ctx, true); }

SEC("cgroup/sendmsg4")
int sendmsg4(struct bpf_sock_addr *ctx) { return balance(ctx, false); }

SEC("cgroup/sendmsg6")
int sendmsg6(struct bpf_sock_addr *ctx) { return balance(ctx, true); }

SEC("cgroup/recvmsg4")
int recvmsg4(struct bpf_sock_addr *ctx) { return reverse(ctx, false); }

SEC("cgroup/recvmsg6")
int recvmsg6(struct bpf_sock_addr *ctx) { return reverse(ctx, true); }

SEC("cgroup/getpeername4")
int getpeername4(struct bpf_sock_addr *ctx) { return reverse(ctx, false); }

SEC("cgroup/getpeername6")
int getpeername6(struct bpf_sock_addr *ctx) { return reverse(ctx, true); }
