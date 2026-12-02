package topology

import (
	"crypto/sha256"
	"encoding/hex"
	"net/netip"
	"slices"
	"strings"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

// segments groups node interfaces into underlay segments. Two interfaces are linked when a probe
// between their nodes was answered on one of them and their prefixes overlap; a segment is a
// connected component of interfaces, so a node with two NICs can be in two segments. Only
// components with at least two nodes and one node of cluster are returned.
//
// Overlapping prefixes contain one another, so the shortest prefix of a component contains every
// member address and becomes its cidr. The name is "<cluster>-<cidr slug>"; when components share
// a cidr, the one whose smallest member name sorts first keeps the plain name and the others get
// "-<smallest member name>" appended.
func segments(cluster string, nodes []Node, reach []Reach) []*v1.Segment {
	type iface struct {
		node   string
		prefix netip.Prefix
	}
	var ifaces []iface
	index := map[iface]int{}
	byName := map[string]*Node{}
	for i := range nodes {
		n := &nodes[i]
		byName[n.Name] = n
		for _, p := range n.Underlay {
			if _, ok := index[iface{n.Name, p}]; !ok {
				index[iface{n.Name, p}] = len(ifaces)
				ifaces = append(ifaces, iface{n.Name, p})
			}
		}
	}

	parent := make([]int, len(ifaces))
	for i := range parent {
		parent[i] = i
	}
	find := func(i int) int {
		for parent[i] != i {
			parent[i] = parent[parent[i]]
			i = parent[i]
		}
		return i
	}
	for _, r := range reach {
		from, to := byName[r.From], byName[r.To]
		if from == nil || to == nil {
			continue
		}
		for _, tp := range to.Underlay {
			if tp.Addr() != r.Addr {
				continue
			}
			for _, fp := range from.Underlay {
				if fp.Overlaps(tp) {
					parent[find(index[iface{from.Name, fp}])] = find(index[iface{to.Name, tp}])
				}
			}
		}
	}

	groups := map[int][]iface{}
	for i, f := range ifaces {
		groups[find(i)] = append(groups[find(i)], f)
	}
	type component struct {
		cidr  netip.Prefix
		nodes []string
	}
	var comps []component
	for _, g := range groups {
		c := component{cidr: g[0].prefix}
		local := false
		for _, f := range g {
			if f.prefix.Bits() < c.cidr.Bits() {
				c.cidr = f.prefix
			}
			c.nodes = append(c.nodes, f.node)
			local = local || byName[f.node].Cluster == cluster
		}
		slices.Sort(c.nodes)
		c.nodes = slices.Compact(c.nodes)
		if len(c.nodes) > 1 && local {
			c.cidr = c.cidr.Masked()
			comps = append(comps, c)
		}
	}
	slices.SortFunc(comps, func(x, y component) int {
		if c := x.cidr.Compare(y.cidr); c != 0 {
			return c
		}
		return strings.Compare(x.nodes[0], y.nodes[0])
	})

	slug := strings.NewReplacer(".", "-", ":", "-", "/", "-")
	out := make([]*v1.Segment, len(comps))
	for i, c := range comps {
		name := cluster + "-" + slug.Replace(c.cidr.String())
		if i > 0 && comps[i-1].cidr == c.cidr {
			name += "-" + c.nodes[0]
		}
		out[i] = &v1.Segment{
			Meta:    &v1.Meta{Name: label(name)},
			Cluster: cluster,
			Cidr:    c.cidr.String(),
			Nodes:   c.nodes,
		}
	}
	slices.SortFunc(out, func(x, y *v1.Segment) int { return strings.Compare(x.Meta.Name, y.Meta.Name) })
	return out
}

// label keeps a generated name a valid DNS label: longer names are cut and made unique with a hash.
func label(s string) string {
	if len(s) <= 63 {
		return s
	}
	sum := sha256.Sum256([]byte(s))
	return s[:54] + "-" + hex.EncodeToString(sum[:4])
}
