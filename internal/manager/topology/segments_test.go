package topology

import (
	"net/netip"
	"slices"
	"strings"
	"testing"
)

func TestSegments(t *testing.T) {
	lan := func(name, cluster, prefix string) Node {
		return Node{Name: name, Cluster: cluster, Underlay: []netip.Prefix{netip.MustParsePrefix(prefix)}}
	}
	reach := func(from, to, addr string) Reach { return Reach{from, to, netip.MustParseAddr(addr)} }
	long := strings.Repeat("n", 60)

	tests := []struct {
		name    string
		cluster string
		nodes   []Node
		reach   []Reach
		want    []string // "name cidr member,member"
	}{
		{
			name:    "aws topology, cross-cluster segments, node without underlay",
			cluster: "c1",
			nodes:   awsNodes(),
			reach:   awsReach(),
			want: []string{
				"c1-10-0-1-0-24 10.0.1.0/24 c1-w1,c2-w2,c3-w1",
				"c1-10-0-2-0-24 10.0.2.0/24 c1-w2,c2-w1",
			},
		},
		{
			name:    "aws topology seen by c3 skips segments without a c3 node",
			cluster: "c3",
			nodes:   awsNodes(),
			reach:   awsReach(),
			want:    []string{"c3-10-0-1-0-24 10.0.1.0/24 c1-w1,c2-w2,c3-w1"},
		},
		{
			name:    "two components with the same cidr",
			cluster: "c1",
			nodes:   []Node{lan("b1", "c1", "10.0.0.1/24"), lan("b2", "c1", "10.0.0.2/24"), lan("a1", "c1", "10.0.0.1/24"), lan("a2", "c1", "10.0.0.2/24")},
			reach:   []Reach{reach("b2", "b1", "10.0.0.1"), reach("a1", "a2", "10.0.0.2")},
			want: []string{
				"c1-10-0-0-0-24 10.0.0.0/24 a1,a2",
				"c1-10-0-0-0-24-b1 10.0.0.0/24 b1,b2",
			},
		},
		{
			name:    "collision name longer than a DNS label is shortened",
			cluster: "c1",
			nodes:   []Node{lan("a1", "c1", "10.0.0.1/24"), lan("a2", "c1", "10.0.0.2/24"), lan(long, "c1", "10.0.0.1/24"), lan(long+"x", "c1", "10.0.0.2/24")},
			reach:   []Reach{reach("a1", "a2", "10.0.0.2"), reach(long, long+"x", "10.0.0.2")},
			want: []string{
				"c1-10-0-0-0-24 10.0.0.0/24 a1,a2",
				label("c1-10-0-0-0-24-"+long) + " 10.0.0.0/24 " + long + "," + long + "x",
			},
		},
		{
			name:    "transitive membership and the shortest prefix as cidr",
			cluster: "c1",
			nodes:   []Node{lan("a", "c1", "10.0.0.5/16"), lan("b", "c1", "10.0.1.6/24"), lan("c", "c2", "10.0.2.7/24")},
			reach:   []Reach{reach("a", "b", "10.0.1.6"), reach("c", "a", "10.0.0.5")},
			want:    []string{"c1-10-0-0-0-16 10.0.0.0/16 a,b,c"},
		},
		{
			name:    "ipv6",
			cluster: "c1",
			nodes:   []Node{lan("a", "c1", "fd00:1::5/64"), lan("b", "c1", "fd00:1::6/64")},
			reach:   []Reach{reach("a", "b", "fd00:1::6")},
			want:    []string{"c1-fd00-1---64 fd00:1::/64 a,b"},
		},
		{
			name:    "overlap without a probe is no segment",
			cluster: "c1",
			nodes:   []Node{lan("a", "c1", "10.0.0.1/24"), lan("b", "c1", "10.0.0.2/24")},
		},
		{
			name:    "probe without overlapping prefixes is no segment",
			cluster: "c1",
			nodes:   []Node{lan("a", "c1", "10.0.0.1/24"), lan("b", "c1", "10.9.0.2/24")},
			reach:   []Reach{reach("a", "b", "10.9.0.2")},
		},
		{
			name:    "probe answered on an address the node does not have",
			cluster: "c1",
			nodes:   []Node{lan("a", "c1", "10.0.0.1/24"), lan("b", "c1", "10.0.0.2/24")},
			reach:   []Reach{reach("a", "b", "10.0.0.9")},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var got []string
			for _, s := range segments(tt.cluster, tt.nodes, tt.reach) {
				if s.Cluster != tt.cluster || s.Trusted || len(s.Meta.Name) > 63 {
					t.Errorf("segment %v: wrong cluster, trust or name length", s)
				}
				got = append(got, s.Meta.Name+" "+s.Cidr+" "+strings.Join(s.Nodes, ","))
			}
			if !slices.Equal(got, tt.want) {
				t.Errorf("got\n%q\nwant\n%q", got, tt.want)
			}
		})
	}
}

func TestLabel(t *testing.T) {
	long := strings.Repeat("a", 64)
	tests := []struct {
		in   string
		want int
	}{
		{"c1-w1--c1-w2", len("c1-w1--c1-w2")},
		{strings.Repeat("a", 63), 63},
		{long, 63},
	}
	for _, tt := range tests {
		if got := label(tt.in); len(got) != tt.want || len(tt.in) <= 63 && got != tt.in {
			t.Errorf("label(%q) = %q", tt.in, got)
		}
	}
	if label(long) == label(long+"b") {
		t.Error("shortened labels are not unique")
	}
}
