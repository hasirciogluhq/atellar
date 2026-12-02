// Package nft owns the one nftables table of Atellar, inet atellar: conntrack
// zones, internet egress NAT, the Service DNAT fallback, NetworkPolicy and the
// filter for the encapsulation port. Apply rebuilds the table in one atomic
// transaction.
//
// Zones. Packets of a routing domain carry its zone in the low 16 bits of
// skb->mark (from_container, from_backbone, SO_MARK); raw prerouting turns it
// into the conntrack zone before conntrack sees the packet, so overlapping
// addresses of different domains never share an entry. Host sockets sending
// into a VRF get the zone of that VRF in raw output.
//
// Internet egress. Replies from the internet arrive on the uplink without a
// mark, so conntrack looks them up in zone 0 and could never find a
// connection tracked in its domain's zone. Connections leaving the domain to
// the uplink therefore get the zone on their original direction only (a
// directional zone): their reply tuples live in zone 0, where masquerade keeps
// them unique even when two domains use the same source address and port.
// Everything else (traffic inside the domain, the DNS address, Services) keeps
// the zone in both directions. Masquerade stores the zone in the ct mark, and
// replies get it back as skb mark, which selects the domain's table through
// the fwmark rule of package endpoint.
//
// NetworkPolicy is enforced in the forward hook for new connections of the
// Default domain that come from a local container; decapsulated packets were
// checked at their source node. Traffic to the node (DNS) and from it
// (probes, ingress tunnels) is never filtered, like Kubernetes allows
// connections between a pod and its node.
package nft

import (
	"bytes"
	"cmp"
	"encoding/binary"
	"fmt"
	"maps"
	"net/netip"
	"slices"
	"strings"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

// Zone is a routing domain present on the node.
type Zone struct {
	Zone   uint16
	VRF    string // the domain's VRF device
	Egress bool   // masquerade traffic leaving the domain to the uplink
}

// Service is a vip Service address whose packets get DNAT when they still
// carry it (runtimes the socket load balancer cannot see: gVisor, microVMs,
// raw sockets).
type Service struct {
	Zone     uint16
	Proto    uint8 // IPPROTO_TCP or IPPROTO_UDP
	Addr     netip.AddrPort
	Backends []netip.AddrPort // ready backends, same family as Addr; none drops the packets
}

// State is the whole content of the table.
type State struct {
	Zones    []Zone
	Services []Service
	// DefaultZone is the zone of the Default domain; 0 means there is none on
	// this node.
	DefaultZone uint16
	// Policy is the NetworkPolicy of the Default domain; nil allows everything.
	Policy *v1.PolicySet
	// Backbone lists the interfaces allowed to deliver encapsulated packets
	// (UDP 7472): WireGuard and trusted underlay interfaces.
	Backbone []string
}

// element is a set element: a key, or for interval sets the inclusive range
// key..end.
type element struct{ key, end []byte }

// zoneKey is a zone as meta mark & 0xffff leaves it in a register.
func zoneKey(zone uint16) []byte { return native32(uint32(zone)) }

// native32 is a 32-bit register value: meta, ct and numgen values are host
// byte order.
func native32(v uint32) []byte { return binary.NativeEndian.AppendUint32(nil, v) }

// Concatenated set keys pad every field to 4 bytes.
func protoKey(p uint8) []byte { return []byte{p, 0, 0, 0} }

func portKey(p uint16) []byte { return []byte{byte(p >> 8), byte(p), 0, 0} }

// ifname is an interface name as meta iifname loads it.
func ifname(name string) []byte {
	b := make([]byte, 16)
	copy(b, name)
	return b
}

// allow holds the allow entries of one family split by what they match: the
// address pair (any protocol), plus the protocol (any port), plus the port.
//
// In each part an entry has one side that is a single address (the compiler
// guarantees it), so two entries either do not overlap or one contains the
// other; contained entries are dropped. The kernel's set for concatenated
// ranges rejects partially overlapping elements, which mixing the three kinds
// in one set would produce.
type allow struct{ any, proto, port []element }

// group collects the entries that differ only in their range side.
type group struct {
	kind      int // 0 any, 1 proto, 2 port
	proto     uint8
	port      uint16
	single    netip.Addr
	singleSrc bool
}

// compileAllow encodes allow entries as src . dst [. l4proto [. dport]] ranges.
func compileAllow(entries []*v1.PolicyEntry) (v4, v6 allow, err error) {
	groups := map[group][]netip.Prefix{}
	for _, e := range entries {
		src, err := parsePrefix(e.GetSrc())
		if err != nil {
			return allow{}, allow{}, err
		}
		dst, err := parsePrefix(e.GetDst())
		if err != nil {
			return allow{}, allow{}, err
		}
		if src.Addr().Is4() != dst.Addr().Is4() {
			return allow{}, allow{}, fmt.Errorf("policy entry %s -> %s mixes families", e.GetSrc(), e.GetDst())
		}
		g, ranged := group{single: src.Addr(), singleSrc: true}, dst
		if !src.IsSingleIP() {
			if !dst.IsSingleIP() {
				return allow{}, allow{}, fmt.Errorf("policy entry %s -> %s has no single address", e.GetSrc(), e.GetDst())
			}
			g, ranged = group{single: dst.Addr()}, src
		}
		switch e.GetProtocol() {
		case v1.Protocol_PROTOCOL_UNSPECIFIED:
		case v1.Protocol_PROTOCOL_TCP, v1.Protocol_PROTOCOL_UDP:
			g.kind, g.proto = 1, 6
			if e.GetProtocol() == v1.Protocol_PROTOCOL_UDP {
				g.proto = 17
			}
			if e.GetPort() < 0 || e.GetPort() > 65535 {
				return allow{}, allow{}, fmt.Errorf("policy entry port %d", e.GetPort())
			}
			if e.GetPort() != 0 {
				g.kind, g.port = 2, uint16(e.GetPort())
			}
		default:
			return allow{}, allow{}, fmt.Errorf("policy entry protocol %s", e.GetProtocol())
		}
		groups[g] = append(groups[g], ranged)
	}
	for g, prefixes := range groups {
		a := &v4
		if g.single.Is6() {
			a = &v6
		}
		parts := [...]*[]element{&a.any, &a.proto, &a.port}
		for _, p := range maximal(prefixes) {
			start, end := rangeBytes(p)
			single := g.single.AsSlice()
			e := element{key: slices.Concat(single, start), end: slices.Concat(single, end)}
			if !g.singleSrc {
				e = element{key: slices.Concat(start, single), end: slices.Concat(end, single)}
			}
			if g.kind >= 1 {
				e.key, e.end = append(e.key, protoKey(g.proto)...), append(e.end, protoKey(g.proto)...)
			}
			if g.kind == 2 {
				e.key, e.end = append(e.key, portKey(g.port)...), append(e.end, portKey(g.port)...)
			}
			*parts[g.kind] = append(*parts[g.kind], e)
		}
	}
	for _, a := range []*allow{&v4, &v6} {
		for _, part := range []*[]element{&a.any, &a.proto, &a.port} {
			slices.SortFunc(*part, func(x, y element) int { return bytes.Compare(x.key, y.key) })
		}
	}
	return v4, v6, nil
}

// maximal drops the prefixes contained in another one; prefixes either nest
// or are disjoint.
func maximal(prefixes []netip.Prefix) []netip.Prefix {
	slices.SortFunc(prefixes, func(a, b netip.Prefix) int { return cmp.Compare(a.Bits(), b.Bits()) })
	var out []netip.Prefix
	for _, p := range prefixes {
		if !slices.ContainsFunc(out, p.Overlaps) {
			out = append(out, p)
		}
	}
	return out
}

// addresses splits single addresses (restricted containers) by family.
func addresses(list []string) (v4, v6 [][]byte, err error) {
	seen := map[netip.Addr]bool{}
	for _, s := range list {
		a, err := netip.ParseAddr(s)
		if err != nil {
			return nil, nil, fmt.Errorf("policy address: %w", err)
		}
		seen[a.Unmap()] = true
	}
	for _, a := range slices.SortedFunc(maps.Keys(seen), netip.Addr.Compare) {
		if a.Is4() {
			v4 = append(v4, a.AsSlice())
		} else {
			v6 = append(v6, a.AsSlice())
		}
	}
	return v4, v6, nil
}

// parsePrefix parses an address or a CIDR.
func parsePrefix(s string) (netip.Prefix, error) {
	if strings.Contains(s, "/") {
		p, err := netip.ParsePrefix(s)
		if err != nil {
			return netip.Prefix{}, fmt.Errorf("policy: %w", err)
		}
		return netip.PrefixFrom(p.Addr().Unmap(), p.Bits()).Masked(), nil
	}
	a, err := netip.ParseAddr(s)
	if err != nil {
		return netip.Prefix{}, fmt.Errorf("policy: %w", err)
	}
	a = a.Unmap()
	return netip.PrefixFrom(a, a.BitLen()), nil
}

// rangeBytes returns the first and last address of p.
func rangeBytes(p netip.Prefix) (start, end []byte) {
	start = p.Masked().Addr().AsSlice()
	end = slices.Clone(start)
	for i := p.Bits(); i < len(end)*8; i++ {
		end[i/8] |= 0x80 >> (i % 8)
	}
	return start, end
}
