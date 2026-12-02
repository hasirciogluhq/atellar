package agent

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"log/slog"
	"maps"
	"net"
	"net/netip"
	"slices"
	"sync"
	"syscall"

	"golang.zx2c4.com/wireguard/wgctrl/wgtypes"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/network/backbone"
	"github.com/hasirciogluhq/atellar/internal/network/datapath"
	"github.com/hasirciogluhq/atellar/internal/network/endpoint"
	"github.com/hasirciogluhq/atellar/internal/network/nft"
	"github.com/hasirciogluhq/atellar/internal/network/origin"
	"github.com/hasirciogluhq/atellar/internal/pki"
)

// netNode is the node's data plane: routing domains, container interfaces,
// the eBPF maps, WireGuard and the nftables table. Map entries are diffed
// against what this process wrote; entries an earlier agent left behind
// stay until a key is reused, which is harmless: kernel routes
// (endpoint.SetRemote) and nftables are always replaced as a whole.
type netNode struct {
	dp         *datapath.Datapath
	bb         *backbone.Backbone
	backboneIP netip.Addr
	kp         *pki.KeyPair
	caPEM      []byte
	log        *slog.Logger

	mu       sync.Mutex
	domains  map[uint32]*domain
	local    map[int]localEndpoint // by host veth ifindex
	routes   map[routeKey]datapath.Route
	services map[datapath.Service]bool
	nodes    map[netip.Addr]datapath.Node
	backbone map[int]string // interfaces with from_backbone attached, by ifindex
}

type domain struct {
	zone  uint16
	links endpoint.Links
	vrf   string
}

type localEndpoint struct {
	id          string // runtime ID
	namespace   string
	name        string
	namespaceID uint32
	domain      uint32
	ipv4, ipv6  netip.Addr
}

type routeKey struct {
	domain uint32
	prefix netip.Prefix
}

// netState is the desired network state of the node.
type netState struct {
	// namespaces of local containers with their own network, by namespace ID
	namespaces map[uint32]*v1.Namespace
	// veths of the desired containers; others are removed
	veths    map[string]bool
	routes   []*v1.Route
	services []*v1.ServiceEntry
	peers    []*v1.Peer
	relays   []*v1.RelaySession
	policy   *v1.PolicySet
}

func openNetwork(pinDir string, backboneIP netip.Addr, wgKey string, kp *pki.KeyPair, caPEM []byte, log *slog.Logger) (*netNode, error) {
	key, err := wgtypes.ParseKey(wgKey)
	if err != nil {
		return nil, err
	}
	bb, err := backbone.Open(backbone.Config{BackboneIP: backboneIP, PrivateKey: key})
	if err != nil {
		return nil, fmt.Errorf("backbone: %w", err)
	}
	dp, err := datapath.Open(pinDir, backboneIP)
	if err != nil {
		bb.Close()
		return nil, err
	}
	if err := dp.AttachCgroup("/sys/fs/cgroup"); err != nil {
		bb.Close()
		dp.Close()
		return nil, err
	}
	n := &netNode{
		dp: dp, bb: bb, backboneIP: backboneIP, kp: kp, caPEM: caPEM, log: log, domains: map[uint32]*domain{}, local: map[int]localEndpoint{},
		routes: map[routeKey]datapath.Route{}, services: map[datapath.Service]bool{}, nodes: map[netip.Addr]datapath.Node{}, backbone: map[int]string{},
	}
	// Domains that exist keep their zones: a new zone would recreate the
	// VRF under running containers.
	zones, _, err := endpoint.List()
	if err != nil {
		n.close()
		return nil, err
	}
	for id, zone := range zones {
		if zone != 0 {
			n.domains[id] = &domain{zone: zone}
		}
	}
	return n, nil
}

func (n *netNode) close() error { return errors.Join(n.dp.Close(), n.bb.Close()) }

func (n *netNode) health() []*v1.PeerState { return n.bb.Health() }

// run reads flow records and serves origin tunnels on the backbone IP
// until ctx ends.
func (n *netNode) run(ctx context.Context, flow func(datapath.Flow)) {
	go func() {
		for ctx.Err() == nil {
			if err := n.dp.ReadFlows(ctx, flow); err != nil && ctx.Err() == nil {
				n.log.Warn("read flows", "err", err)
				sleep(ctx, retryEvery)
			}
		}
	}()
	srv := origin.Server{KeyPair: n.kp, CAPEM: n.caPEM, Lookup: n.lookup, Log: n.log}
	for ctx.Err() == nil {
		ln, err := net.Listen("tcp", netip.AddrPortFrom(n.backboneIP, origin.Port).String())
		if err == nil {
			stop := context.AfterFunc(ctx, func() { ln.Close() })
			err = srv.Serve(ln)
			stop()
		}
		if ctx.Err() == nil {
			n.log.Warn("origin listener", "err", err)
			sleep(ctx, retryEvery)
		}
	}
}

// vethName is the host side veth of a container: "atl" and 12 hex digits,
// within the 15 bytes of an interface name.
func vethName(id string) string {
	h := sha256.Sum256([]byte(id))
	return "atl" + hex.EncodeToString(h[:6])
}

// ensureDomain creates or refreshes a routing domain; n.mu is held.
func (n *netNode) ensureDomain(id uint32, egress bool) (*domain, error) {
	d := n.domains[id]
	if d == nil {
		d = &domain{zone: n.freeZone()}
		if d.zone == 0 {
			return nil, errors.New("no free conntrack zone")
		}
	}
	links, err := endpoint.EnsureDomain(endpoint.Domain{ID: id, Zone: d.zone, Egress: egress})
	if err != nil {
		return nil, fmt.Errorf("domain %d: %w", id, err)
	}
	if links != d.links {
		vrf, err := net.InterfaceByIndex(links.VRF)
		if err != nil {
			return nil, err
		}
		err = errors.Join(n.dp.SetDomain(links.Tx, id), n.dp.AttachTx(links.Tx))
		if err != nil {
			return nil, fmt.Errorf("domain %d: %w", id, err)
		}
		d.links, d.vrf = links, vrf.Name
	}
	n.domains[id] = d
	return d, nil
}

func (n *netNode) freeZone() uint16 {
	used := map[uint16]bool{}
	for _, d := range n.domains {
		used[d.zone] = true
	}
	for z := uint16(1); z != 0; z++ {
		if !used[z] {
			return z
		}
	}
	return 0
}

// egress reports whether a domain leaks to the uplink: a Private domain
// when its namespace allows it, the shared Default domain when any of its
// namespaces on the node does.
func egress(id uint32, namespaces map[uint32]*v1.Namespace) bool {
	for _, ns := range namespaces {
		if datapath.DomainID(ns) == id && ns.GetInternetEgress() {
			return true
		}
	}
	return false
}

func (n *netNode) attach(c *v1.Container, ns *v1.Namespace) (string, error) {
	v4, err4 := netip.ParseAddr(c.GetStatus().GetIpv4())
	v6, err6 := netip.ParseAddr(c.GetStatus().GetIpv6())
	if err := errors.Join(err4, err6); err != nil {
		return "", fmt.Errorf("container addresses: %w", err)
	}
	id := runtimeID(c)
	n.mu.Lock()
	defer n.mu.Unlock()
	domainID := datapath.DomainID(ns)
	d := n.domains[domainID]
	if d == nil || d.links.VRF == 0 {
		var err error
		if d, err = n.ensureDomain(domainID, egress(domainID, map[uint32]*v1.Namespace{0: ns})); err != nil {
			return "", err
		}
	}
	if err := n.dp.SetNamespace(ns.GetNamespaceId(), n.nsEntry(d, domainID)); err != nil {
		return "", err
	}
	path, err := endpoint.NewNetNS(id)
	if err != nil {
		return "", err
	}
	ifindex, err := endpoint.AddContainer(endpoint.Container{HostName: vethName(id), NetNS: path, Domain: domainID, IPv4: v4, IPv6: v6})
	if err != nil {
		return "", err
	}
	ep := datapath.Endpoint{
		NamespaceID: ns.GetNamespaceId(), IPv4: v4, IPv6: v6, MAC: endpoint.MAC(v4),
		Bandwidth: uint64(c.GetSpec().GetResources().GetBandwidthBps() / 8),
	}
	if err := errors.Join(n.dp.SetEndpoint(ifindex, ep), n.dp.AttachContainer(ifindex)); err != nil {
		return "", err
	}
	n.local[ifindex] = localEndpoint{
		id: id, namespace: c.GetMeta().GetNamespace(), name: c.GetMeta().GetName(), namespaceID: ns.GetNamespaceId(), domain: domainID, ipv4: v4, ipv6: v6,
	}
	return path, nil
}

func (n *netNode) nsEntry(d *domain, domainID uint32) datapath.Namespace {
	return datapath.Namespace{TxIfindex: d.links.Tx, Zone: d.zone, Stack: domainID == datapath.DefaultDomain}
}

// detach removes a container's interface and network namespace by its
// runtime ID; missing parts are fine.
func (n *netNode) detach(id string) error {
	n.mu.Lock()
	defer n.mu.Unlock()
	var err error
	if l, lerr := net.InterfaceByName(vethName(id)); lerr == nil {
		err = errors.Join(n.dp.DeleteEndpoint(l.Index), n.dp.Detach(l.Index))
		delete(n.local, l.Index)
	}
	return errors.Join(err, endpoint.RemoveContainer(vethName(id)), endpoint.DeleteNetNS(id))
}

func (n *netNode) cgroup(old, new uint64, ns *v1.Namespace) error {
	var err error
	if old != 0 && old != new {
		err = n.dp.DeleteCgroupDomain(old)
	}
	if new != 0 && ns != nil {
		err = errors.Join(err, n.dp.SetCgroupDomain(new, datapath.DomainID(ns)))
	}
	return err
}

func (n *netNode) dialer(ns *v1.Namespace) func(ctx context.Context, network, addr string) (net.Conn, error) {
	return func(ctx context.Context, network, addr string) (net.Conn, error) {
		n.mu.Lock()
		d := n.domains[datapath.DomainID(ns)]
		n.mu.Unlock()
		if d == nil || d.vrf == "" {
			return nil, fmt.Errorf("domain of %s is not on the node", ns.GetMeta().GetName())
		}
		return origin.Route{VRF: d.vrf, Zone: d.zone}.DialContext(ctx, network, addr)
	}
}

// lookup is the origin server's view: only containers on this node are
// reachable through it.
func (n *netNode) lookup(t origin.Target) (origin.Route, bool) {
	n.mu.Lock()
	defer n.mu.Unlock()
	for _, ep := range n.local {
		if ep.namespaceID == t.NamespaceID && (ep.ipv4 == t.IP || ep.ipv6 == t.IP) {
			if d := n.domains[ep.domain]; d != nil && d.vrf != "" {
				return origin.Route{VRF: d.vrf, Zone: d.zone}, true
			}
		}
	}
	return origin.Route{}, false
}

// container names the container behind a host veth, for flow records.
func (n *netNode) container(ifindex int) (namespace, name string) {
	n.mu.Lock()
	defer n.mu.Unlock()
	ep := n.local[ifindex]
	return ep.namespace, ep.name
}

// apply brings the node's network to s. It continues past errors and
// returns them all, so one bad object does not block the rest.
func (n *netNode) apply(s netState) error {
	n.mu.Lock()
	defer n.mu.Unlock()
	var errs []error
	fail := func(err error) {
		if err != nil {
			errs = append(errs, err)
		}
	}

	// Domains and namespaces.
	want := map[uint32]bool{}
	for _, ns := range s.namespaces {
		want[datapath.DomainID(ns)] = true
	}
	for id := range want {
		_, err := n.ensureDomain(id, egress(id, s.namespaces))
		fail(err)
	}
	for _, ns := range s.namespaces {
		if d := n.domains[datapath.DomainID(ns)]; d != nil && d.links.VRF != 0 {
			fail(n.dp.SetNamespace(ns.GetNamespaceId(), n.nsEntry(d, datapath.DomainID(ns))))
		}
	}

	// Stale interfaces, then domains nobody needs.
	zones, veths, err := endpoint.List()
	fail(err)
	for _, v := range veths {
		if s.veths[v] {
			continue
		}
		if l, err := net.InterfaceByName(v); err == nil {
			fail(errors.Join(n.dp.DeleteEndpoint(l.Index), n.dp.Detach(l.Index)))
			delete(n.local, l.Index)
		}
		fail(endpoint.RemoveContainer(v))
	}
	for id := range zones {
		if want[id] {
			continue
		}
		if d := n.domains[id]; d != nil && d.links.Tx != 0 {
			fail(errors.Join(n.dp.DeleteDomain(d.links.Tx), n.dp.Detach(d.links.Tx)))
		}
		fail(endpoint.RemoveDomain(id))
		delete(n.domains, id)
	}

	// Remote prefixes: eBPF routes and the kernel routes into atl-tx.
	routes := map[routeKey]datapath.Route{}
	remote := map[uint32][]netip.Prefix{}
	for _, r := range s.routes {
		p, err1 := netip.ParsePrefix(r.GetPrefix())
		node, err2 := netip.ParseAddr(r.GetNodeBackboneIp())
		if err := errors.Join(err1, err2); err != nil || !want[r.GetDomainId()] {
			fail(err)
			continue
		}
		routes[routeKey{r.GetDomainId(), p}] = datapath.Route{Node: node, NamespaceID: r.GetNamespaceId()}
		remote[r.GetDomainId()] = append(remote[r.GetDomainId()], p)
	}
	for k, r := range routes {
		if n.routes[k] != r {
			fail(n.dp.SetRoute(k.domain, k.prefix, r))
		}
	}
	for k := range n.routes {
		if _, ok := routes[k]; !ok {
			fail(n.dp.DeleteRoute(k.domain, k.prefix))
		}
	}
	n.routes = routes
	for id := range want {
		fail(endpoint.SetRemote(id, remote[id]))
	}

	// Peers and the nodes map.
	fail(n.bb.SetPeers(s.peers))
	fail(n.bb.SetRelays(s.relays))
	nodes := n.bb.Nodes()
	for ip, nd := range nodes {
		if n.nodes[ip] != nd {
			fail(n.dp.SetNode(ip, nd))
		}
		if _, ok := n.backbone[nd.Ifindex]; !ok && nd.Ifindex != 0 {
			if l, err := net.InterfaceByIndex(nd.Ifindex); err != nil {
				fail(err)
			} else if err := n.dp.AttachBackbone(nd.Ifindex); err != nil {
				fail(err)
			} else {
				n.backbone[nd.Ifindex] = l.Name
			}
		}
	}
	for ip := range n.nodes {
		if _, ok := nodes[ip]; !ok {
			fail(n.dp.DeleteNode(ip))
		}
	}
	n.nodes = nodes

	// Services: socket LB maps and the DNAT fallback.
	services := map[datapath.Service]bool{}
	var dnat []nft.Service
	for _, e := range s.services {
		d := n.domains[e.GetDomainId()]
		if d == nil {
			continue
		}
		for _, svc := range serviceAddrs(e) {
			services[svc.key] = true
			fail(n.dp.SetService(svc.key, svc.local, svc.remote))
			dnat = append(dnat, nft.Service{Zone: d.zone, Proto: svc.key.Proto, Addr: svc.key.Addr, Backends: preferLocal(svc.local, svc.remote)})
		}
	}
	for k := range n.services {
		if !services[k] {
			fail(n.dp.DeleteService(k))
		}
	}
	n.services = services

	// nftables, as a whole.
	st := nft.State{Services: dnat, Backbone: slices.Sorted(maps.Values(n.backbone))}
	for id, d := range n.domains {
		if d.vrf == "" {
			continue
		}
		st.Zones = append(st.Zones, nft.Zone{Zone: d.zone, VRF: d.vrf, Egress: egress(id, s.namespaces)})
		if id == datapath.DefaultDomain {
			st.DefaultZone, st.Policy = d.zone, s.policy
		}
	}
	fail(nft.Apply(st))
	return errors.Join(errs...)
}

type serviceAddr struct {
	key           datapath.Service
	local, remote []netip.AddrPort
}

// serviceAddrs expands a Service into one entry per address family and
// port, with the backends of the same family on the target port.
func serviceAddrs(e *v1.ServiceEntry) []serviceAddr {
	var out []serviceAddr
	for _, ip := range []string{e.GetIpv4(), e.GetIpv6()} {
		addr, err := netip.ParseAddr(ip)
		if err != nil {
			continue
		}
		for _, p := range e.GetPorts() {
			proto := uint8(syscall.IPPROTO_TCP)
			if p.GetProtocol() == v1.Protocol_PROTOCOL_UDP {
				proto = syscall.IPPROTO_UDP
			}
			target := uint16(p.GetTargetPort())
			if target == 0 {
				target = uint16(p.GetPort())
			}
			s := serviceAddr{key: datapath.Service{DomainID: e.GetDomainId(), Proto: proto, Addr: netip.AddrPortFrom(addr, uint16(p.GetPort()))}}
			for _, b := range e.GetBackends() {
				bip := b.GetIpv4()
				if addr.Is6() {
					bip = b.GetIpv6()
				}
				ba, err := netip.ParseAddr(bip)
				if err != nil {
					continue
				}
				if b.GetLocal() {
					s.local = append(s.local, netip.AddrPortFrom(ba, target))
				} else {
					s.remote = append(s.remote, netip.AddrPortFrom(ba, target))
				}
			}
			out = append(out, s)
		}
	}
	return out
}

// preferLocal returns the same-cluster backends unless there are none.
func preferLocal(a, b []netip.AddrPort) []netip.AddrPort {
	if len(a) > 0 {
		return a
	}
	return b
}
