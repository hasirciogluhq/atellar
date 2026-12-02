// Package topology decides how node pairs reach each other: underlay segments, the path type per
// pair, relay assignment, and the WireGuard peers and relay sessions the Manager pushes to agents.
package topology

import (
	"net/netip"
	"slices"
	"strings"
	"time"

	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/network/backbone"
)

const (
	relayPortMin = 51900
	relayPortMax = 51999

	// A hole punch that is not up for punchTimeout failed; the pair then relays for punchBackoff.
	punchTimeout = 30 * time.Second
	punchBackoff = 10 * time.Minute
)

type Node struct {
	Name, Cluster string
	BackboneIP    netip.Addr
	PublicKey     string
	// Private interface addresses with prefix length, outside the backbone pool.
	Underlay []netip.Prefix
	// Public IP verified with a UDP probe; invalid when the node is behind NAT.
	Public netip.Addr
	// Source IP the Manager saw the node connect from.
	ObservedIP netip.Addr
	// NAT-mapped WireGuard endpoints peers observed for the node, preferred first.
	Mapped []netip.AddrPort
	// Labeled atellar.io/relay=true; relays only with a valid Public.
	Relay bool
}

// Reach records that From's probe was answered on To's underlay address Addr.
type Reach struct {
	From, To string
	Addr     netip.Addr
}

// Health is what a local node reports about one of its peers.
type Health struct {
	Up  bool
	RTT time.Duration
}

type Input struct {
	// Cluster of the calling Manager.
	Cluster string
	// Every node named by Pairs or by a relay of Paths.
	Nodes []Node
	Reach []Reach
	// Node pairs that need a path, in any order.
	Pairs [][2]string
	// Existing paths from the Hub, with operator overrides.
	Paths []*v1.Path
	// Operator trust flags by segment name.
	Trusted map[string]bool
	// Health keyed by {local node, peer}.
	Health map[[2]string]Health
	Now    time.Time
}

type Output struct {
	Segments []*v1.Segment
	// Paths of the pairs this cluster owns (node_a is local).
	Paths []*v1.Path
	// WireGuard peers by local node.
	Peers map[string][]*v1.Peer
	// Relay sessions by local relay node.
	Relays map[string][]*v1.RelaySession
}

// Planner keeps the hole punching state between plans. The zero value is ready to use.
type Planner struct {
	punch map[string]punch
}

type punch struct {
	// Start of the punch or last time it was up; start of the backoff when failed.
	since  time.Time
	failed bool
}

type plan struct {
	Input
	nodes map[string]*Node
	reach map[Reach]bool
	segs  map[string][]*v1.Segment // by member
	old   map[string]*v1.Path
}

// Plan decides the paths of the owned pairs and derives peers and relay sessions. Hole punching
// times out only when Plan runs, so the Manager calls it periodically as well as on changes.
func (p *Planner) Plan(in Input) Output {
	t := plan{
		Input: in,
		nodes: map[string]*Node{},
		reach: map[Reach]bool{},
		segs:  map[string][]*v1.Segment{},
		old:   map[string]*v1.Path{},
	}
	for i := range in.Nodes {
		t.nodes[in.Nodes[i].Name] = &in.Nodes[i]
	}
	for _, r := range in.Reach {
		t.reach[r] = true
	}
	out := Output{Segments: segments(in.Cluster, in.Nodes, in.Reach)}
	for _, s := range out.Segments {
		for _, n := range s.Nodes {
			t.segs[n] = append(t.segs[n], s)
		}
	}
	for _, path := range in.Paths {
		t.old[path.GetMeta().GetName()] = path
	}

	var pairs [][2]string
	for _, pr := range in.Pairs {
		if pr[0] > pr[1] {
			pr[0], pr[1] = pr[1], pr[0]
		}
		if pr[0] != pr[1] && t.nodes[pr[0]] != nil && t.nodes[pr[1]] != nil {
			pairs = append(pairs, pr)
		}
	}
	slices.SortFunc(pairs, func(x, y [2]string) int {
		return strings.Compare(x[0]+"\x00"+x[1], y[0]+"\x00"+y[1])
	})
	pairs = slices.Compact(pairs)

	punch := map[string]punch{}
	var followed []*v1.Path
	for _, pr := range pairs {
		name := label(pr[0] + "--" + pr[1])
		old := t.old[name]
		if t.nodes[pr[0]].Cluster != in.Cluster {
			if old != nil {
				followed = append(followed, old)
			}
			continue
		}
		path := &v1.Path{Meta: &v1.Meta{Name: name}, NodeA: pr[0], NodeB: pr[1], Override: old.GetOverride()}
		path.Type = p.choose(&t, path, punch)
		out.Paths = append(out.Paths, path)
	}
	p.punch = punch
	t.assignRelays(out.Paths)

	out.Peers = map[string][]*v1.Peer{}
	out.Relays = map[string][]*v1.RelaySession{}
	for _, path := range out.Paths {
		if h := in.Health[[2]string{path.NodeA, path.NodeB}]; path.Type != v1.PathType_PATH_TYPE_UNSPECIFIED && h.Up {
			path.Up, path.RttMicros, path.LastOk = true, h.RTT.Microseconds(), timestamppb.New(in.Now)
		} else {
			path.LastOk = t.old[path.Meta.Name].GetLastOk()
		}
		if path.Type == v1.PathType_PATH_TYPE_WIREGUARD_RELAY {
			out.Relays[path.Relay] = append(out.Relays[path.Relay], &v1.RelaySession{
				Port: uint32(path.RelayPort),
				AIp:  sourceIP(t.nodes[path.NodeA]),
				BIp:  sourceIP(t.nodes[path.NodeB]),
			})
		}
	}
	for _, path := range append(out.Paths, followed...) {
		for _, side := range [2][2]string{{path.NodeA, path.NodeB}, {path.NodeB, path.NodeA}} {
			local := t.nodes[side[0]]
			if local.Cluster != in.Cluster {
				continue
			}
			if peer := t.peer(local, t.nodes[side[1]], path); peer != nil {
				out.Peers[local.Name] = append(out.Peers[local.Name], peer)
			}
		}
	}

	slices.SortFunc(out.Paths, func(x, y *v1.Path) int { return strings.Compare(x.Meta.Name, y.Meta.Name) })
	for _, peers := range out.Peers {
		slices.SortFunc(peers, func(x, y *v1.Peer) int { return strings.Compare(x.Node, y.Node) })
	}
	for _, sessions := range out.Relays {
		slices.SortFunc(sessions, func(x, y *v1.RelaySession) int { return int(x.Port) - int(y.Port) })
	}
	return out
}

// choose returns the path type of an owned pair. A pin applies only when it is feasible with the
// known facts; otherwise the normal order decides. RELAY may still become UNSPECIFIED in
// assignRelays when no relay port is free.
func (p *Planner) choose(t *plan, path *v1.Path, next map[string]punch) v1.PathType {
	ov := path.Override
	if ov.GetDisabled() {
		return v1.PathType_PATH_TYPE_UNSPECIFIED
	}
	a, b := t.nodes[path.NodeA], t.nodes[path.NodeB]
	seg := t.shared(a.Name, b.Name)
	// Trusted underlay never crosses clusters: both sides must agree on the arrival device and
	// only the owner decides.
	sameCluster := b.Cluster == t.Cluster
	public := a.Public.IsValid() || b.Public.IsValid()
	// Punching needs both NAT mappings: each side sends to the other's.
	mapped := len(a.Mapped) > 0 && len(b.Mapped) > 0
	relay := slices.ContainsFunc(t.Nodes, func(n Node) bool { return t.eligible(n.Name, path) })

	feasible := map[v1.PathType]bool{
		v1.PathType_PATH_TYPE_UNDERLAY:           seg != nil && sameCluster,
		v1.PathType_PATH_TYPE_WIREGUARD_UNDERLAY: seg != nil,
		v1.PathType_PATH_TYPE_WIREGUARD_DIRECT:   public || mapped,
		v1.PathType_PATH_TYPE_WIREGUARD_RELAY:    relay,
	}
	switch {
	case feasible[ov.GetPin()]:
		return ov.GetPin()
	case seg != nil && sameCluster && t.Trusted[seg.Meta.Name]:
		return v1.PathType_PATH_TYPE_UNDERLAY
	case seg != nil:
		return v1.PathType_PATH_TYPE_WIREGUARD_UNDERLAY
	case public:
		return v1.PathType_PATH_TYPE_WIREGUARD_DIRECT
	// Without a relay, punching is the only chance, so it never gives up.
	case mapped && (!relay || p.punching(path.Meta.Name, t.Health[[2]string{a.Name, b.Name}].Up, t.Now, next)):
		return v1.PathType_PATH_TYPE_WIREGUARD_DIRECT
	}
	return v1.PathType_PATH_TYPE_WIREGUARD_RELAY
}

// punching advances the hole punching state of a pair behind NAT on both sides and reports
// whether to keep punching (DIRECT) instead of relaying.
func (p *Planner) punching(name string, up bool, now time.Time, next map[string]punch) bool {
	s, ok := p.punch[name]
	switch {
	case !ok, s.failed && now.Sub(s.since) >= punchBackoff:
		s = punch{since: now}
	case s.failed:
	case up:
		s.since = now
	case now.Sub(s.since) >= punchTimeout:
		s = punch{since: now, failed: true}
	}
	next[name] = s
	return !s.failed
}

// shared returns a segment containing both nodes, a trusted one first.
func (t *plan) shared(a, b string) *v1.Segment {
	var found *v1.Segment
	for _, s := range t.segs[a] {
		if !slices.Contains(s.Nodes, b) {
			continue
		}
		if t.Trusted[s.Meta.Name] {
			return s
		}
		if found == nil {
			found = s
		}
	}
	return found
}

// eligible reports whether node name may relay the path. Only local relays are used, so this
// Manager is the only one assigning their ports.
func (t *plan) eligible(name string, path *v1.Path) bool {
	r := t.nodes[name]
	return r != nil && r.Cluster == t.Cluster && r.Relay && r.Public.IsValid() &&
		name != path.NodeA && name != path.NodeB && !slices.Contains(path.Override.GetForbidRelays(), name)
}

// assignRelays sets relay and relay_port of the RELAY paths. A path keeps the override relay, or
// else its current relay, while eligible, and keeps its port when still free; new assignments go
// to the relay with the fewest sessions, then the lowest RTT to the pair, then the name.
func (t *plan) assignRelays(paths []*v1.Path) {
	type port struct {
		relay string
		port  int32
	}
	load := map[string]int{}
	taken := map[port]bool{}
	freePort := func(relay string) int32 {
		for p := int32(relayPortMin); p <= relayPortMax; p++ {
			if !taken[port{relay, p}] {
				return p
			}
		}
		return 0
	}

	var pending []*v1.Path
	for _, path := range paths {
		if path.Type != v1.PathType_PATH_TYPE_WIREGUARD_RELAY {
			continue
		}
		old := t.old[path.Meta.Name]
		switch {
		case t.eligible(path.Override.GetRelay(), path):
			path.Relay = path.Override.GetRelay()
		case t.eligible(old.GetRelay(), path):
			path.Relay = old.GetRelay()
		}
		if path.Relay != "" {
			load[path.Relay]++
			if p := (port{path.Relay, old.GetRelayPort()}); p.relay == old.GetRelay() &&
				p.port >= relayPortMin && p.port <= relayPortMax && !taken[p] {
				taken[p] = true
				path.RelayPort = p.port
				continue
			}
		}
		pending = append(pending, path)
	}

	for _, path := range pending {
		if path.Relay == "" {
			best, bestRTT := "", time.Duration(0)
			for _, n := range t.Nodes {
				if !t.eligible(n.Name, path) || freePort(n.Name) == 0 {
					continue
				}
				rtt := t.rtt(path.NodeA, n.Name) + t.rtt(path.NodeB, n.Name)
				if best == "" || load[n.Name] < load[best] ||
					load[n.Name] == load[best] && (rtt < bestRTT || rtt == bestRTT && n.Name < best) {
					best, bestRTT = n.Name, rtt
				}
			}
			path.Relay = best
			load[best]++
		}
		p := freePort(path.Relay)
		if path.Relay == "" || p == 0 {
			// No relay with a free port: the pair is unreachable until one appears.
			path.Type, path.Relay = v1.PathType_PATH_TYPE_UNSPECIFIED, ""
			continue
		}
		taken[port{path.Relay, p}] = true
		path.RelayPort = p
	}
}

// rtt is the reported RTT between two nodes; an unknown or down link counts as one hour.
func (t *plan) rtt(a, b string) time.Duration {
	for _, k := range [][2]string{{a, b}, {b, a}} {
		if h, ok := t.Health[k]; ok && h.Up {
			return h.RTT
		}
	}
	return time.Hour
}

// peer builds local's WireGuard peer for the counterpart of path, or nil when it has no endpoint
// to use.
func (t *plan) peer(local, peer *Node, path *v1.Path) *v1.Peer {
	pr := &v1.Peer{
		Node:       peer.Name,
		Cluster:    peer.Cluster,
		BackboneIp: peer.BackboneIP.String(),
		PublicKey:  peer.PublicKey,
		PathType:   path.Type,
		Keepalive: path.Type != v1.PathType_PATH_TYPE_UNDERLAY &&
			(!local.Public.IsValid() || path.Type == v1.PathType_PATH_TYPE_WIREGUARD_RELAY),
	}
	for _, p := range peer.Underlay {
		pr.Candidates = append(pr.Candidates, netip.AddrPortFrom(p.Addr(), backbone.ProbePort).String())
	}
	for _, m := range peer.Mapped {
		pr.Candidates = append(pr.Candidates, m.String())
	}
	slices.Sort(pr.Candidates)
	pr.Candidates = slices.Compact(pr.Candidates)

	// An empty WireGuard endpoint is fine: WireGuard learns it from the peer's first handshake.
	switch path.Type {
	case v1.PathType_PATH_TYPE_UNSPECIFIED:
		return nil
	case v1.PathType_PATH_TYPE_UNDERLAY:
		ip := t.underlayIP(local, peer)
		if !ip.IsValid() {
			return nil
		}
		pr.Endpoint = ip.String()
	case v1.PathType_PATH_TYPE_WIREGUARD_UNDERLAY:
		if ip := t.underlayIP(local, peer); ip.IsValid() {
			pr.Endpoint = netip.AddrPortFrom(ip, backbone.WireGuardPort).String()
		}
	case v1.PathType_PATH_TYPE_WIREGUARD_DIRECT:
		if peer.Public.IsValid() {
			pr.Endpoint = netip.AddrPortFrom(peer.Public, backbone.WireGuardPort).String()
		} else if len(peer.Mapped) > 0 {
			pr.Endpoint = peer.Mapped[0].String()
		}
	case v1.PathType_PATH_TYPE_WIREGUARD_RELAY:
		r := t.nodes[path.Relay]
		if r == nil || !r.Public.IsValid() {
			return nil
		}
		pr.Endpoint = netip.AddrPortFrom(r.Public, uint16(path.RelayPort)).String()
	}
	return pr
}

// underlayIP returns peer's address on the underlay it shares with local: inside their shared
// segment, or overlapping one of local's prefixes when this Manager saw no probe between them
// (a cross-cluster path decided elsewhere). A probe-confirmed address wins.
func (t *plan) underlayIP(local, peer *Node) netip.Addr {
	seg := t.shared(local.Name, peer.Name)
	var cidr netip.Prefix
	if seg != nil {
		cidr = netip.MustParsePrefix(seg.Cidr)
	}
	var found netip.Addr
	for _, p := range peer.Underlay {
		if seg != nil && !cidr.Contains(p.Addr()) ||
			seg == nil && !slices.ContainsFunc(local.Underlay, p.Overlaps) {
			continue
		}
		if t.reach[Reach{local.Name, peer.Name, p.Addr()}] {
			return p.Addr()
		}
		if !found.IsValid() {
			found = p.Addr()
		}
	}
	return found
}

// sourceIP is the address a relay sees the node's packets come from.
func sourceIP(n *Node) string {
	switch {
	case n.Public.IsValid():
		return n.Public.String()
	case n.ObservedIP.IsValid():
		return n.ObservedIP.String()
	}
	return ""
}
