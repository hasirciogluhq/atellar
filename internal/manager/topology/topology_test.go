package topology

import (
	"fmt"
	"net/netip"
	"testing"
	"time"

	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

var (
	ip       = netip.MustParseAddr
	t0       = time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)
	segA     = "c1-10-0-1-0-24"
	relayPin = &v1.PathOverride{Pin: v1.PathType_PATH_TYPE_WIREGUARD_RELAY}
)

// awsNodes is the e2e topology: seg-a 10.0.1.0/24 and seg-b 10.0.2.0/24 span clusters, c3-w2 has
// no underlay, and c1-w2 and c2-w2 are behind NAT in different segments.
func awsNodes() []Node {
	n := func(name, cluster, backbone, underlay, public, observed, mapped string, relay bool) Node {
		node := Node{Name: name, Cluster: cluster, BackboneIP: ip(backbone), PublicKey: "key-" + name, Relay: relay}
		if underlay != "" {
			node.Underlay = []netip.Prefix{netip.MustParsePrefix(underlay)}
		}
		if public != "" {
			node.Public, node.ObservedIP = ip(public), ip(public)
		} else {
			node.ObservedIP = ip(observed)
		}
		if mapped != "" {
			node.Mapped = []netip.AddrPort{netip.MustParseAddrPort(mapped)}
		}
		return node
	}
	return []Node{
		n("c1-w1", "c1", "100.64.0.1", "10.0.1.11/24", "203.0.113.11", "", "", true),
		n("c1-w2", "c1", "100.64.0.2", "10.0.2.12/24", "", "198.51.100.12", "198.51.100.12:40012", false),
		n("c2-w1", "c2", "100.64.0.3", "10.0.2.21/24", "203.0.113.21", "", "", true),
		n("c2-w2", "c2", "100.64.0.4", "10.0.1.22/24", "", "198.51.100.22", "198.51.100.22:40022", false),
		n("c3-w1", "c3", "100.64.0.5", "10.0.1.31/24", "203.0.113.31", "", "", true),
		n("c3-w2", "c3", "100.64.0.6", "", "203.0.113.32", "", "", false),
	}
}

func awsReach() []Reach {
	return []Reach{
		{"c1-w1", "c2-w2", ip("10.0.1.22")},
		{"c3-w1", "c1-w1", ip("10.0.1.11")},
		{"c1-w2", "c2-w1", ip("10.0.2.21")},
	}
}

// awsInput is cluster c1's view: every pair with a c1 node.
func awsInput() Input {
	in := Input{Cluster: "c1", Nodes: awsNodes(), Reach: awsReach(), Now: t0}
	for _, a := range []string{"c1-w1", "c1-w2"} {
		for _, n := range in.Nodes {
			if n.Name != a && !(a == "c1-w2" && n.Name == "c1-w1") {
				in.Pairs = append(in.Pairs, [2]string{n.Name, a})
			}
		}
	}
	return in
}

// node returns a pointer into in.Nodes, adding a node of cluster c1 when missing.
func node(in *Input, name string) *Node {
	for i := range in.Nodes {
		if in.Nodes[i].Name == name {
			return &in.Nodes[i]
		}
	}
	in.Nodes = append(in.Nodes, Node{Name: name, Cluster: "c1", BackboneIP: ip("100.64.1.1"), PublicKey: "key-" + name})
	return &in.Nodes[len(in.Nodes)-1]
}

// addRelay adds a second public relay of c1 without underlay.
func addRelay(in *Input) {
	r := node(in, "c1-r2")
	r.Relay, r.Public = true, ip("203.0.113.12")
}

// addLocal adds c1-w3, NAT'd on seg-a, confirmed by a probe to c1-w1.
func addLocal(in *Input) {
	node(in, "c1-w3").Underlay = []netip.Prefix{netip.MustParsePrefix("10.0.1.13/24")}
	in.Reach = append(in.Reach, Reach{"c1-w3", "c1-w1", ip("10.0.1.11")})
	in.Pairs = append(in.Pairs, [2]string{"c1-w1", "c1-w3"})
}

func noMapped(in *Input) {
	node(in, "c1-w2").Mapped = nil
	node(in, "c2-w2").Mapped = nil
}

func override(in *Input, name string, ov *v1.PathOverride) {
	in.Paths = append(in.Paths, &v1.Path{Meta: &v1.Meta{Name: name}, Override: ov})
}

func relayPath(name, relay string, port int32) *v1.Path {
	return &v1.Path{Meta: &v1.Meta{Name: name}, Type: v1.PathType_PATH_TYPE_WIREGUARD_RELAY, Relay: relay, RelayPort: port}
}

func summary(p *v1.Path) string {
	s := p.Type.String()[len("PATH_TYPE_"):]
	if p.Relay != "" {
		s += fmt.Sprintf(" %s:%d", p.Relay, p.RelayPort)
	}
	return s
}

func TestPaths(t *testing.T) {
	tests := []struct {
		name string
		mod  func(*Input)
		want map[string]string // subset of the owned paths
	}{
		{
			name: "aws topology",
			mod:  func(*Input) {},
			want: map[string]string{
				"c1-w1--c1-w2": "WIREGUARD_DIRECT",
				"c1-w1--c2-w1": "WIREGUARD_DIRECT",
				"c1-w1--c2-w2": "WIREGUARD_UNDERLAY",
				"c1-w1--c3-w1": "WIREGUARD_UNDERLAY",
				"c1-w1--c3-w2": "WIREGUARD_DIRECT",
				"c1-w2--c2-w1": "WIREGUARD_UNDERLAY",
				"c1-w2--c2-w2": "WIREGUARD_DIRECT", // hole punching
				"c1-w2--c3-w1": "WIREGUARD_DIRECT",
				"c1-w2--c3-w2": "WIREGUARD_DIRECT",
			},
		},
		{
			name: "trusted segment: underlay inside the cluster, wireguard across clusters",
			mod: func(in *Input) {
				addLocal(in)
				in.Trusted = map[string]bool{segA: true}
			},
			want: map[string]string{"c1-w1--c1-w3": "UNDERLAY", "c1-w1--c2-w2": "WIREGUARD_UNDERLAY"},
		},
		{
			name: "untrusted segment inside the cluster",
			mod:  addLocal,
			want: map[string]string{"c1-w1--c1-w3": "WIREGUARD_UNDERLAY"},
		},
		{
			name: "disabled",
			mod: func(in *Input) {
				override(in, "c1-w1--c1-w2", &v1.PathOverride{Disabled: true, Pin: v1.PathType_PATH_TYPE_WIREGUARD_DIRECT})
			},
			want: map[string]string{"c1-w1--c1-w2": "UNSPECIFIED"},
		},
		{
			name: "pins",
			mod: func(in *Input) {
				addLocal(in)
				override(in, "c1-w1--c1-w3", &v1.PathOverride{Pin: v1.PathType_PATH_TYPE_UNDERLAY})
				override(in, "c1-w2--c3-w2", relayPin)
				override(in, "c1-w2--c2-w1", &v1.PathOverride{Pin: v1.PathType_PATH_TYPE_WIREGUARD_DIRECT})
			},
			want: map[string]string{
				"c1-w1--c1-w3": "UNDERLAY",
				"c1-w2--c3-w2": "WIREGUARD_RELAY c1-w1:51900",
				"c1-w2--c2-w1": "WIREGUARD_DIRECT",
			},
		},
		{
			name: "infeasible pins fall through",
			mod: func(in *Input) {
				override(in, "c1-w1--c2-w2", &v1.PathOverride{Pin: v1.PathType_PATH_TYPE_UNDERLAY}) // cross-cluster
				override(in, "c1-w1--c1-w2", relayPin)                                              // c1-w1 is the only relay
				override(in, "c1-w1--c3-w2", &v1.PathOverride{Pin: v1.PathType_PATH_TYPE_WIREGUARD_UNDERLAY})
			},
			want: map[string]string{
				"c1-w1--c2-w2": "WIREGUARD_UNDERLAY",
				"c1-w1--c1-w2": "WIREGUARD_DIRECT",
				"c1-w1--c3-w2": "WIREGUARD_DIRECT",
			},
		},
		{
			name: "both behind NAT without mapping relay",
			mod:  noMapped,
			want: map[string]string{"c1-w2--c2-w2": "WIREGUARD_RELAY c1-w1:51900"},
		},
		{
			name: "one side's mapping alone cannot punch",
			mod:  func(in *Input) { node(in, "c2-w2").Mapped = nil },
			want: map[string]string{"c1-w2--c2-w2": "WIREGUARD_RELAY c1-w1:51900"},
		},
		{
			name: "no relay: unreachable",
			mod: func(in *Input) {
				noMapped(in)
				node(in, "c1-w1").Relay = false
			},
			want: map[string]string{"c1-w2--c2-w2": "UNSPECIFIED"},
		},
		{
			name: "no relay: punching never gives up",
			mod:  func(in *Input) { node(in, "c1-w1").Relay = false },
			want: map[string]string{"c1-w2--c2-w2": "WIREGUARD_DIRECT"},
		},
		{
			name: "relays of other clusters are never used",
			mod: func(in *Input) {
				noMapped(in)
				override(in, "c1-w2--c2-w2", &v1.PathOverride{Relay: "c2-w1"})
			},
			want: map[string]string{"c1-w2--c2-w2": "WIREGUARD_RELAY c1-w1:51900"},
		},
		{
			name: "forced relay",
			mod: func(in *Input) {
				noMapped(in)
				addRelay(in)
				override(in, "c1-w2--c2-w2", &v1.PathOverride{Relay: "c1-w1"})
			},
			want: map[string]string{"c1-w2--c2-w2": "WIREGUARD_RELAY c1-w1:51900"},
		},
		{
			name: "forbidden relay",
			mod: func(in *Input) {
				noMapped(in)
				addRelay(in)
				override(in, "c1-w2--c2-w2", &v1.PathOverride{ForbidRelays: []string{"c1-r2"}})
			},
			want: map[string]string{"c1-w2--c2-w2": "WIREGUARD_RELAY c1-w1:51900"},
		},
		{
			name: "only relay forbidden: unreachable",
			mod: func(in *Input) {
				noMapped(in)
				override(in, "c1-w2--c2-w2", &v1.PathOverride{ForbidRelays: []string{"c1-w1"}})
			},
			want: map[string]string{"c1-w2--c2-w2": "UNSPECIFIED"},
		},
		{
			name: "relay with the lowest rtt",
			mod: func(in *Input) {
				noMapped(in)
				addRelay(in)
				in.Health = map[[2]string]Health{
					{"c1-w2", "c1-w1"}: {Up: true, RTT: 5 * time.Millisecond},
					{"c1-r2", "c1-w2"}: {Up: true, RTT: 20 * time.Millisecond},
				}
			},
			want: map[string]string{"c1-w2--c2-w2": "WIREGUARD_RELAY c1-w1:51900"},
		},
		{
			name: "relay sessions spread, then name",
			mod: func(in *Input) {
				noMapped(in)
				addRelay(in)
				node(in, "c1-n3")
				in.Pairs = append(in.Pairs, [2]string{"c1-w2", "c1-n3"}, [2]string{"c2-w2", "c1-n3"})
			},
			want: map[string]string{
				"c1-n3--c1-w2": "WIREGUARD_RELAY c1-r2:51900",
				"c1-n3--c2-w2": "WIREGUARD_RELAY c1-w1:51900",
				"c1-w2--c2-w2": "WIREGUARD_RELAY c1-r2:51901",
			},
		},
		{
			name: "relay and port kept, new pairs get the smallest free port",
			mod: func(in *Input) {
				noMapped(in)
				addRelay(in)
				node(in, "c1-n3")
				in.Pairs = append(in.Pairs, [2]string{"c1-w2", "c1-n3"}, [2]string{"c2-w2", "c1-n3"})
				in.Paths = append(in.Paths, relayPath("c1-w2--c2-w2", "c1-w1", 51905), relayPath("c1-n3--c2-w2", "c1-w1", 51900))
			},
			want: map[string]string{
				"c1-n3--c1-w2": "WIREGUARD_RELAY c1-r2:51900",
				"c1-n3--c2-w2": "WIREGUARD_RELAY c1-w1:51900",
				"c1-w2--c2-w2": "WIREGUARD_RELAY c1-w1:51905",
			},
		},
		{
			name: "a changed relay and a duplicate port get new ports",
			mod: func(in *Input) {
				noMapped(in)
				addRelay(in)
				node(in, "c1-n3")
				in.Pairs = append(in.Pairs, [2]string{"c1-w2", "c1-n3"}, [2]string{"c2-w2", "c1-n3"})
				in.Paths = append(in.Paths,
					relayPath("c1-n3--c1-w2", "c1-w1", 51901),
					relayPath("c1-n3--c2-w2", "c1-w1", 51900),
					relayPath("c1-w2--c2-w2", "c1-w1", 51900))
				in.Paths[len(in.Paths)-3].Override = &v1.PathOverride{Relay: "c1-r2"}
			},
			want: map[string]string{
				"c1-n3--c1-w2": "WIREGUARD_RELAY c1-r2:51900",
				"c1-n3--c2-w2": "WIREGUARD_RELAY c1-w1:51900",
				"c1-w2--c2-w2": "WIREGUARD_RELAY c1-w1:51901",
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			in := awsInput()
			tt.mod(&in)
			out := new(Planner).Plan(in)
			got := map[string]string{}
			for _, p := range out.Paths {
				got[p.Meta.Name] = summary(p)
			}
			for name, want := range tt.want {
				if got[name] != want {
					t.Errorf("%s = %q, want %q", name, got[name], want)
				}
			}
		})
	}
}

func TestPeers(t *testing.T) {
	cands := func(c ...string) []string { return c }
	tests := []struct {
		name        string
		mod         func(*Input)
		local, peer string
		want        *v1.Peer // nil: no peer
	}{
		{
			name: "direct to a public peer from behind NAT", local: "c1-w2", peer: "c1-w1",
			want: &v1.Peer{PathType: v1.PathType_PATH_TYPE_WIREGUARD_DIRECT, Endpoint: "203.0.113.11:51820",
				Keepalive: true, Candidates: cands("10.0.1.11:7474")},
		},
		{
			name: "direct to a NAT'd peer uses its mapping", local: "c1-w1", peer: "c1-w2",
			want: &v1.Peer{PathType: v1.PathType_PATH_TYPE_WIREGUARD_DIRECT, Endpoint: "198.51.100.12:40012",
				Candidates: cands("10.0.2.12:7474", "198.51.100.12:40012")},
		},
		{
			name: "hole punching", local: "c1-w2", peer: "c2-w2",
			want: &v1.Peer{PathType: v1.PathType_PATH_TYPE_WIREGUARD_DIRECT, Endpoint: "198.51.100.22:40022",
				Keepalive: true, Candidates: cands("10.0.1.22:7474", "198.51.100.22:40022")},
		},
		{
			name: "wireguard underlay", local: "c1-w1", peer: "c2-w2",
			want: &v1.Peer{PathType: v1.PathType_PATH_TYPE_WIREGUARD_UNDERLAY, Endpoint: "10.0.1.22:51820",
				Candidates: cands("10.0.1.22:7474", "198.51.100.22:40022")},
		},
		{
			name: "wireguard underlay from behind NAT", local: "c1-w2", peer: "c2-w1",
			want: &v1.Peer{PathType: v1.PathType_PATH_TYPE_WIREGUARD_UNDERLAY, Endpoint: "10.0.2.21:51820",
				Keepalive: true, Candidates: cands("10.0.2.21:7474")},
		},
		{
			name: "trusted underlay", local: "c1-w3", peer: "c1-w1",
			mod: func(in *Input) {
				addLocal(in)
				in.Trusted = map[string]bool{segA: true}
			},
			want: &v1.Peer{PathType: v1.PathType_PATH_TYPE_UNDERLAY, Endpoint: "10.0.1.11",
				Candidates: cands("10.0.1.11:7474")},
		},
		{
			name: "relay", local: "c1-w2", peer: "c2-w2", mod: noMapped,
			want: &v1.Peer{PathType: v1.PathType_PATH_TYPE_WIREGUARD_RELAY, Endpoint: "203.0.113.11:51900",
				Keepalive: true, Candidates: cands("10.0.1.22:7474")},
		},
		{
			name: "relay from a public node keeps alive", local: "c1-w1", peer: "c3-w2",
			mod: func(in *Input) {
				addRelay(in)
				override(in, "c1-w1--c3-w2", relayPin)
			},
			want: &v1.Peer{PathType: v1.PathType_PATH_TYPE_WIREGUARD_RELAY, Endpoint: "203.0.113.12:51900", Keepalive: true},
		},
		{
			name: "disabled", local: "c1-w1", peer: "c1-w2",
			mod: func(in *Input) { override(in, "c1-w1--c1-w2", &v1.PathOverride{Disabled: true}) },
		},
		{
			name: "unreachable", local: "c1-w2", peer: "c2-w2",
			mod: func(in *Input) {
				noMapped(in)
				node(in, "c1-w1").Relay = false
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			in := awsInput()
			if tt.mod != nil {
				tt.mod(&in)
			}
			out := new(Planner).Plan(in)
			var got *v1.Peer
			for _, p := range out.Peers[tt.local] {
				if p.Node == tt.peer {
					got = p
				}
			}
			if tt.want != nil {
				peer := node(&in, tt.peer)
				tt.want.Node, tt.want.Cluster, tt.want.PublicKey = peer.Name, peer.Cluster, peer.PublicKey
				tt.want.BackboneIp = peer.BackboneIP.String()
			}
			if !proto.Equal(got, tt.want) {
				t.Errorf("got %v, want %v", got, tt.want)
			}
		})
	}
}

func TestRelaySessions(t *testing.T) {
	in := awsInput()
	noMapped(&in)
	override(&in, "c1-w2--c3-w2", relayPin)
	out := new(Planner).Plan(in)
	want := []*v1.RelaySession{
		{Port: 51900, AIp: "198.51.100.12", BIp: "198.51.100.22"},
		{Port: 51901, AIp: "198.51.100.12", BIp: "203.0.113.32"},
	}
	got := out.Relays["c1-w1"]
	if len(out.Relays) != 1 || len(got) != len(want) {
		t.Fatalf("relays = %v", out.Relays)
	}
	for i := range want {
		if !proto.Equal(got[i], want[i]) {
			t.Errorf("session %d = %v, want %v", i, got[i], want[i])
		}
	}
}

func TestFollower(t *testing.T) {
	tests := []struct {
		name     string
		existing []*v1.Path
		want     string // c2-w2's endpoint for the c1 node, "" for no peer
		peer     string
	}{
		{
			name:     "relay decided by c1",
			existing: []*v1.Path{relayPath("c1-w2--c2-w2", "c1-w1", 51907)},
			peer:     "c1-w2",
			want:     "203.0.113.11:51907",
		},
		{
			name: "wireguard underlay decided by c1 without a probe seen by c2",
			existing: []*v1.Path{{Meta: &v1.Meta{Name: "c1-w1--c2-w2"}, NodeA: "c1-w1", NodeB: "c2-w2",
				Type: v1.PathType_PATH_TYPE_WIREGUARD_UNDERLAY}},
			peer: "c1-w1",
			want: "10.0.1.11:51820",
		},
		{name: "no path yet", peer: "c1-w2"},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			for _, p := range tt.existing {
				p.NodeA, p.NodeB = tt.peer, "c2-w2"
			}
			in := Input{
				Cluster: "c2",
				Nodes:   awsNodes(),
				Pairs:   [][2]string{{"c2-w2", tt.peer}, {"c2-w1", "c2-w2"}},
				Paths:   tt.existing,
				Now:     t0,
			}
			out := new(Planner).Plan(in)
			if len(out.Paths) != 1 || out.Paths[0].Meta.Name != "c2-w1--c2-w2" {
				t.Errorf("paths = %v, want only the owned c2-w1--c2-w2", out.Paths)
			}
			got := ""
			for _, p := range out.Peers["c2-w2"] {
				if p.Node == tt.peer {
					got = p.Endpoint
				}
			}
			if got != tt.want {
				t.Errorf("endpoint = %q, want %q", got, tt.want)
			}
		})
	}
}

func TestHolePunching(t *testing.T) {
	const pair = "c1-w2--c2-w2"
	steps := []struct {
		at   time.Duration
		up   bool
		want string
	}{
		{0, false, "WIREGUARD_DIRECT"},
		{20 * time.Second, false, "WIREGUARD_DIRECT"},
		{29 * time.Second, true, "WIREGUARD_DIRECT"},
		{58 * time.Second, false, "WIREGUARD_DIRECT"},
		{59 * time.Second, false, "WIREGUARD_RELAY c1-w1:51900"},
		{59*time.Second + 5*time.Minute, true, "WIREGUARD_RELAY c1-w1:51900"},
		{59*time.Second + 10*time.Minute, false, "WIREGUARD_DIRECT"},
		{89*time.Second + 10*time.Minute, false, "WIREGUARD_RELAY c1-w1:51900"},
	}
	var p Planner
	var paths []*v1.Path
	for _, s := range steps {
		in := awsInput()
		in.Pairs = [][2]string{{"c1-w2", "c2-w2"}}
		in.Paths, in.Now = paths, t0.Add(s.at)
		in.Health = map[[2]string]Health{{"c1-w2", "c2-w2"}: {Up: s.up}}
		out := p.Plan(in)
		if got := summary(out.Paths[0]); got != s.want {
			t.Errorf("at %v: %s = %q, want %q", s.at, pair, got, s.want)
		}
		paths = out.Paths
	}
}

func TestPathHealth(t *testing.T) {
	old := timestamppb.New(t0.Add(-time.Minute))
	tests := []struct {
		name    string
		health  Health
		ov      *v1.PathOverride
		wantUp  bool
		wantRTT int64
		wantOK  *timestamppb.Timestamp
	}{
		{"up", Health{Up: true, RTT: 3 * time.Millisecond}, nil, true, 3000, timestamppb.New(t0)},
		{"down keeps last_ok", Health{RTT: 3 * time.Millisecond}, nil, false, 0, old},
		{"disabled is never up", Health{Up: true}, &v1.PathOverride{Disabled: true}, false, 0, old},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			in := awsInput()
			in.Pairs = [][2]string{{"c1-w1", "c1-w2"}}
			in.Paths = []*v1.Path{{Meta: &v1.Meta{Name: "c1-w1--c1-w2"}, LastOk: old, Override: tt.ov}}
			in.Health = map[[2]string]Health{{"c1-w1", "c1-w2"}: tt.health}
			p := new(Planner).Plan(in).Paths[0]
			if p.Up != tt.wantUp || p.RttMicros != tt.wantRTT || !proto.Equal(p.LastOk, tt.wantOK) || !proto.Equal(p.Override, tt.ov) {
				t.Errorf("got %v", p)
			}
		})
	}
}
