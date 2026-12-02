package manager

import (
	"bytes"
	"cmp"
	"context"
	"crypto/rand"
	"maps"
	"net"
	"net/netip"
	"slices"
	"sync"
	"time"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/manager/topology"
	"github.com/hasirciogluhq/atellar/internal/network/backbone"
	"github.com/hasirciogluhq/atellar/internal/network/datapath"
	"github.com/hasirciogluhq/atellar/internal/store"
)

const (
	probeEvery   = 15 * time.Second
	probeTimeout = 2 * time.Second
	// Node labels with a meaning.
	LabelRelay   = "atellar.io/relay"
	LabelIngress = "atellar.io/ingress"
)

// planPaths decides how every needed node pair talks.
func (m *Manager) planPaths(st *state) {
	in := topology.Input{Cluster: m.cluster(), Now: m.now(), Paths: st.v.paths, Trusted: map[string]bool{}}
	for name, s := range st.v.segments {
		in.Trusted[name] = s.GetTrusted()
	}
	m.mu.Lock()
	public := maps.Clone(m.public)
	// NAT mappings of each node as its direct peers observed them: those
	// reported here, and through its status those reported to its own
	// Manager (added below), counted per observer.
	mapped := map[string]map[netip.AddrPort]int{}
	for k, ep := range m.observed {
		if mapped[k[1]] == nil {
			mapped[k[1]] = map[netip.AddrPort]int{}
		}
		mapped[k[1]][ep]++
	}
	in.Health = maps.Clone(m.health)
	for k, a := range m.reach {
		in.Reach = append(in.Reach, topology.Reach{From: k[0], To: k[1], Addr: a})
	}
	m.mu.Unlock()

	var local []string
	add := func(n *v1.Node, pub netip.Addr) {
		s := n.GetStatus()
		tn := topology.Node{
			Name: n.GetMeta().GetName(), Cluster: n.GetCluster(), PublicKey: s.GetWireguardPublicKey(),
			Public: pub, Mapped: natEndpoints(mapped[n.GetMeta().GetName()], s.GetNatEndpoints()), Relay: n.GetMeta().GetLabels()[LabelRelay] == "true",
		}
		tn.BackboneIP, _ = netip.ParseAddr(s.GetBackboneIp())
		tn.ObservedIP, _ = netip.ParseAddr(s.GetObservedIp())
		for _, a := range s.GetAddresses() {
			// Shared private networks only; CGNAT space is the backbone's.
			p, err := netip.ParsePrefix(a)
			if err == nil && p.Addr().IsPrivate() && p.Addr() != pub && p.Addr() != tn.ObservedIP {
				tn.Underlay = append(tn.Underlay, p)
			}
		}
		in.Nodes = append(in.Nodes, tn)
	}
	for _, n := range st.nodes {
		add(n, public[n.GetMeta().GetName()])
		local = append(local, n.GetMeta().GetName())
	}
	for _, n := range st.v.nodes {
		if n.GetCluster() != m.cluster() {
			pub, _ := netip.ParseAddr(n.GetStatus().GetPublicIp())
			add(n, pub)
		}
	}
	for i, a := range local {
		for _, b := range local[i+1:] {
			in.Pairs = append(in.Pairs, [2]string{a, b})
		}
	}
	in.Pairs = append(in.Pairs, m.crossPairs(st)...)
	out := m.planner.Plan(in)
	m.mu.Lock()
	m.plan = out
	m.mu.Unlock()
}

// crossPairs are the pairs with a node of another cluster that need a
// path: both host containers of one routing domain, or one is an ingress
// node and the other hosts a backend of an Ingress.
func (m *Manager) crossPairs(st *state) [][2]string {
	domains := map[string]map[uint32]bool{} // node -> domains it hosts
	host := func(node string, ns *v1.Namespace) {
		if ns == nil || node == "" {
			return
		}
		if domains[node] == nil {
			domains[node] = map[uint32]bool{}
		}
		domains[node][datapath.DomainID(ns)] = true
	}
	for _, c := range st.containers {
		if !c.GetSpec().GetHostNetwork() {
			host(c.GetStatus().GetNode(), st.v.namespaces[c.GetMeta().GetNamespace()])
		}
	}
	for _, e := range st.v.endpoints {
		host(e.GetNode(), st.v.namespaces[e.GetNamespace()])
	}
	backends := map[string]bool{}
	for _, b := range m.ingressBackends(st) {
		backends[b.node] = true
	}
	isIngress := func(name string) bool { return st.v.nodes[name].GetMeta().GetLabels()[LabelIngress] == "true" }
	var pairs [][2]string
	for _, l := range st.nodes {
		ln := l.GetMeta().GetName()
		for rn, r := range st.v.nodes {
			if r.GetCluster() == m.cluster() {
				continue
			}
			need := isIngress(ln) && backends[rn] || isIngress(rn) && backends[ln]
			for d := range domains[ln] {
				need = need || domains[rn][d]
			}
			if need {
				pairs = append(pairs, [2]string{ln, rn})
			}
		}
	}
	return pairs
}

// probeLoop checks which connected nodes the Manager can reach on the
// address it sees them connect from; only those count as public. A node
// behind NAT (or a firewall) does not answer.
func (m *Manager) probeLoop(ctx context.Context) {
	tick := time.NewTicker(probeEvery)
	defer tick.Stop()
	for {
		m.mu.Lock()
		targets := map[string]netip.Addr{}
		for name, c := range m.agents {
			targets[name] = c.observed
		}
		m.mu.Unlock()
		var wg sync.WaitGroup
		results := make(map[string]netip.Addr, len(targets))
		var mu sync.Mutex
		for name, addr := range targets {
			wg.Go(func() {
				ok := addr.IsValid() && probe(ctx, addr)
				mu.Lock()
				if ok {
					results[name] = addr
				}
				mu.Unlock()
			})
		}
		wg.Wait()
		m.mu.Lock()
		changed := false
		for name := range targets {
			if m.public[name] != results[name] {
				changed = true
				if results[name].IsValid() {
					m.public[name] = results[name]
				} else {
					delete(m.public, name)
				}
			}
		}
		m.mu.Unlock()
		if changed {
			m.trigger()
		}
		select {
		case <-ctx.Done():
			return
		case <-tick.C:
		}
	}
}

// probe sends one echo request to addr's probe port.
func probe(ctx context.Context, addr netip.Addr) bool {
	conn, err := net.ListenUDP("udp", nil)
	if err != nil {
		return false
	}
	defer conn.Close()
	msg := make([]byte, len(backbone.ProbeMagic)+8)
	copy(msg, backbone.ProbeMagic)
	_, _ = rand.Read(msg[len(backbone.ProbeMagic):])
	deadline := time.Now().Add(probeTimeout)
	if d, ok := ctx.Deadline(); ok && d.Before(deadline) {
		deadline = d
	}
	_ = conn.SetDeadline(deadline)
	dst := net.UDPAddrFromAddrPort(netip.AddrPortFrom(addr, backbone.ProbePort))
	buf := make([]byte, 64)
	for range 3 {
		if _, err := conn.WriteToUDP(msg, dst); err != nil {
			return false
		}
		_ = conn.SetReadDeadline(time.Now().Add(probeTimeout / 3))
		n, from, err := conn.ReadFromUDPAddrPort(buf)
		if err == nil && from.Addr().Unmap() == addr && bytes.Equal(buf[:n], msg) {
			return true
		}
		if time.Now().After(deadline) {
			break
		}
	}
	return false
}

// ingressBackend is one container behind an Ingress.
type ingressBackend struct {
	ingress *v1.Ingress
	node    string
	backend *v1.IngressBackend
}

// ingressBackends resolves every Ingress to the ready containers of its
// Service, in this cluster and in others.
func (m *Manager) ingressBackends(st *state) []ingressBackend {
	backbone := map[string]string{}
	for name, n := range st.v.nodes {
		backbone[name] = n.GetStatus().GetBackboneIp()
	}
	var out []ingressBackend
	for _, ing := range st.v.ingresses {
		ns := st.v.namespaces[ing.GetMeta().GetNamespace()]
		svc := st.service(ing.GetMeta().GetNamespace(), ing.GetService())
		if ns == nil || svc == nil {
			continue
		}
		port := ing.GetServicePort()
		for _, p := range svc.GetPorts() {
			if p.GetPort() == ing.GetServicePort() && p.GetTargetPort() != 0 {
				port = p.GetTargetPort()
			}
		}
		for _, b := range st.backends(m.cluster(), svc) {
			out = append(out, ingressBackend{ing, b.node, &v1.IngressBackend{
				NodeBackboneIp: backbone[b.node], NamespaceId: ns.GetNamespaceId(), Ip: b.ipv4, Port: port, Local: b.local,
			}})
		}
	}
	return out
}

func (st *state) service(ns, name string) *v1.Service {
	for _, s := range st.v.services {
		if s.GetMeta().GetNamespace() == ns && s.GetMeta().GetName() == name {
			return s
		}
	}
	return nil
}

// backend is a ready container selected by a Service.
type backend struct {
	node, ipv4, ipv6 string
	local            bool
}

// backends are the ready containers matching a Service's selector in its
// namespace, in every cluster; local ones first.
func (st *state) backends(cluster string, svc *v1.Service) []backend {
	var out []backend
	ns := svc.GetMeta().GetNamespace()
	for _, c := range st.containers {
		s := c.GetStatus()
		if c.GetMeta().GetNamespace() == ns && s.GetReady() && s.GetIpv4() != "" && store.Matches(svc.GetSelector(), c.GetMeta().GetLabels()) {
			out = append(out, backend{s.GetNode(), s.GetIpv4(), s.GetIpv6(), s.GetCluster() == cluster})
		}
	}
	for _, e := range st.v.endpoints {
		if e.GetNamespace() == ns && e.GetReady() && store.Matches(svc.GetSelector(), e.GetLabels()) {
			out = append(out, backend{e.GetNode(), e.GetIpv4(), e.GetIpv6(), false})
		}
	}
	return out
}

// natEndpoints merges a node's NAT mappings seen here with those in its
// status, the one most peers see first: a NAT that ran out of its port for
// one destination maps others elsewhere.
func natEndpoints(seen map[netip.AddrPort]int, status []string) []netip.AddrPort {
	counts := maps.Clone(seen)
	if counts == nil {
		counts = map[netip.AddrPort]int{}
	}
	for _, e := range status {
		if ep, err := netip.ParseAddrPort(e); err == nil {
			counts[ep]++
		}
	}
	out := slices.Collect(maps.Keys(counts))
	slices.SortFunc(out, func(a, b netip.AddrPort) int {
		return cmp.Or(counts[b]-counts[a], a.Compare(b))
	})
	return out
}
