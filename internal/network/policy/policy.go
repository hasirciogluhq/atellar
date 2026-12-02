// Package policy compiles NetworkPolicies into the flat PolicySet each node
// enforces for its Default routing domain.
//
// Enforcement happens at the source node only and is stateful: replies of an
// allowed connection pass through conntrack. A node checks a new packet from
// src to dst against its PolicySet like this:
//
//	allowed = (src not in egress_restricted  or some egress_allow entry matches)
//	      and (dst not in ingress_restricted or some ingress_allow entry matches)
//
// An entry matches when src is inside entry.src, dst is inside entry.dst
// (each a single address or a CIDR), and protocol and port match. Protocol
// PROTOCOL_UNSPECIFIED means every protocol (port is then 0); port 0 means
// every port of the protocol. Entries never mix IPv4 and IPv6.
//
// egress_restricted only lists containers on the node. ingress_restricted
// lists containers on every node, and ingress_allow holds the entries whose
// src can originate on the node: local container addresses and CIDRs (which
// also cover host and ingress traffic).
package policy

import (
	"cmp"
	"maps"
	"net/netip"
	"slices"
	"strings"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// Endpoint is a container as policies see it.
type Endpoint struct {
	Namespace string
	Labels    map[string]string
	// Node hosting the container; node names are unique across clusters.
	Node       string
	IPv4, IPv6 netip.Addr
}

// Compiled holds every policy with its selectors resolved, so the per-node
// sets are built without matching selectors again.
type Compiled struct {
	ingress, egress   []direction
	ingressRestricted []string
}

// direction is one policy's ingress or egress side.
type direction struct {
	selected byNode
	rules    []rule
}

type rule struct {
	peers byNode
	cidrs []netip.Prefix
	ports []port
}

type port struct {
	protocol v1.Protocol
	number   int32
}

// byNode maps a node to the single-address prefixes of its containers.
type byNode map[string][]netip.Prefix

var (
	everyPort = []port{{}}
	anywhere  = []netip.Prefix{netip.MustParsePrefix("0.0.0.0/0"), netip.MustParsePrefix("::/0")}
)

// Compile resolves the selectors of every policy in a Default namespace.
// Policies, namespaces and endpoints outside Default namespaces are ignored.
func Compile(policies []*v1.NetworkPolicy, namespaces []*v1.Namespace, endpoints []Endpoint) *Compiled {
	defaults := map[string]*v1.Namespace{}
	for _, ns := range namespaces {
		if ns.GetNetworkType() == v1.NetworkType_NETWORK_TYPE_DEFAULT {
			defaults[ns.GetMeta().GetName()] = ns
		}
	}
	inNamespace := map[string][]Endpoint{}
	for _, ep := range endpoints {
		if defaults[ep.Namespace] != nil {
			inNamespace[ep.Namespace] = append(inNamespace[ep.Namespace], ep)
		}
	}

	c := &Compiled{}
	restricted := map[string]struct{}{}
	for _, p := range policies {
		ns := p.GetMeta().GetNamespace()
		if defaults[ns] == nil {
			continue
		}
		selected := byNode{}
		for _, ep := range inNamespace[ns] {
			if store.Matches(p.GetSelector(), ep.Labels) {
				selected.add(ep)
			}
		}
		if p.GetRestrictIngress() {
			c.ingress = append(c.ingress, direction{selected, compileRules(p.GetIngress(), ns, defaults, inNamespace)})
			for _, prefixes := range selected {
				for _, a := range prefixes {
					restricted[address(a)] = struct{}{}
				}
			}
		}
		if p.GetRestrictEgress() {
			c.egress = append(c.egress, direction{selected, compileRules(p.GetEgress(), ns, defaults, inNamespace)})
		}
	}
	c.ingressRestricted = slices.Sorted(maps.Keys(restricted))
	return c
}

func compileRules(rules []*v1.PolicyRule, ns string, defaults map[string]*v1.Namespace, inNamespace map[string][]Endpoint) []rule {
	out := make([]rule, 0, len(rules))
	for _, r := range rules {
		cr := rule{peers: byNode{}, ports: everyPort}
		if len(r.GetPeers()) == 0 {
			cr.cidrs = anywhere
		}
		for _, peer := range r.GetPeers() {
			if peer.GetCidr() != "" {
				// An invalid CIDR (rejected by the API) allows nothing.
				if prefix, err := netip.ParsePrefix(peer.GetCidr()); err == nil {
					cr.cidrs = append(cr.cidrs, prefix.Masked())
				}
				continue
			}
			names := []string{ns}
			if len(peer.GetNamespaceSelector()) > 0 {
				names = names[:0]
				for name, n := range defaults {
					if store.Matches(peer.GetNamespaceSelector(), n.GetMeta().GetLabels()) {
						names = append(names, name)
					}
				}
			}
			for _, name := range names {
				for _, ep := range inNamespace[name] {
					if store.Matches(peer.GetSelector(), ep.Labels) {
						cr.peers.add(ep)
					}
				}
			}
		}
		if len(r.GetPorts()) > 0 {
			cr.ports = make([]port, 0, len(r.GetPorts()))
			for _, p := range r.GetPorts() {
				// Like Kubernetes, a port without a protocol means TCP.
				cr.ports = append(cr.ports, port{cmp.Or(p.GetProtocol(), v1.Protocol_PROTOCOL_TCP), p.GetPort()})
			}
		}
		out = append(out, cr)
	}
	return out
}

func (b byNode) add(ep Endpoint) {
	for _, a := range []netip.Addr{ep.IPv4, ep.IPv6} {
		if a.IsValid() {
			b[ep.Node] = append(b[ep.Node], netip.PrefixFrom(a, a.BitLen()))
		}
	}
}

// Node returns the PolicySet node enforces.
func (c *Compiled) Node(node string) *v1.PolicySet {
	egressRestricted := map[string]struct{}{}
	egress, ingress := entries{}, entries{}
	for _, d := range c.egress {
		local := d.selected[node]
		for _, a := range local {
			egressRestricted[address(a)] = struct{}{}
		}
		for _, r := range d.rules {
			for _, peers := range r.peers {
				egress.add(local, peers, r.ports)
			}
			egress.add(local, r.cidrs, r.ports)
		}
	}
	for _, d := range c.ingress {
		for _, r := range d.rules {
			local := r.peers[node]
			if len(local) == 0 && len(r.cidrs) == 0 {
				continue
			}
			for _, dst := range d.selected {
				ingress.add(local, dst, r.ports)
				ingress.add(r.cidrs, dst, r.ports)
			}
		}
	}
	return &v1.PolicySet{
		EgressRestricted:  slices.Sorted(maps.Keys(egressRestricted)),
		EgressAllow:       egress.sorted(),
		IngressRestricted: slices.Clone(c.ingressRestricted),
		IngressAllow:      ingress.sorted(),
	}
}

type entry struct {
	src, dst string
	port     port
}

type entries map[entry]struct{}

// add allows every src to reach every dst of the same family on ports.
func (e entries) add(srcs, dsts []netip.Prefix, ports []port) {
	for _, s := range srcs {
		for _, d := range dsts {
			if s.Addr().Is4() != d.Addr().Is4() {
				continue
			}
			for _, p := range ports {
				e[entry{address(s), address(d), p}] = struct{}{}
			}
		}
	}
}

func (e entries) sorted() []*v1.PolicyEntry {
	keys := slices.SortedFunc(maps.Keys(e), func(a, b entry) int {
		return cmp.Or(strings.Compare(a.src, b.src), strings.Compare(a.dst, b.dst),
			cmp.Compare(a.port.protocol, b.port.protocol), cmp.Compare(a.port.number, b.port.number))
	})
	out := make([]*v1.PolicyEntry, len(keys))
	for i, k := range keys {
		out[i] = &v1.PolicyEntry{Src: k.src, Dst: k.dst, Protocol: k.port.protocol, Port: k.port.number}
	}
	return out
}

// address formats a single-address prefix as the bare address.
func address(p netip.Prefix) string {
	if p.IsSingleIP() {
		return p.Addr().String()
	}
	return p.String()
}
