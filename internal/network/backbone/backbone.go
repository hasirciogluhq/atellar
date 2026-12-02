// Package backbone connects a node to its peers: the backbone dummy device
// with the node's backbone IP, the WireGuard device and its peers, the kernel
// routes to peer backbone IPs, probing, and the relay forwarder.
//
// Hole punching needs nothing beyond WireGuard itself. For a pair behind NAT
// on both sides the Manager pushes each side the other's NAT-mapped endpoint
// (as a public peer observed it) with keepalive. Both kernels then send
// handshake initiations to each other's mapping: on setting the keepalive,
// every 5s while a handshake is pending, and on every persistent keepalive
// and probe after that. The outgoing packets open each NAT for the other
// side's packets, which works for endpoint-independent mapping NATs; a
// symmetric NAT never answers and the Manager falls back to a relay. Once
// authenticated packets arrive WireGuard roams to their source, so SetPeers
// sets an endpoint only when the Manager changes it.
package backbone

import (
	"errors"
	"fmt"
	"maps"
	"net"
	"net/netip"
	"os"
	"sync"
	"syscall"
	"time"

	"github.com/vishvananda/netlink"
	"golang.zx2c4.com/wireguard/wgctrl"
	"golang.zx2c4.com/wireguard/wgctrl/wgtypes"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/network/datapath"
)

const (
	// WireGuardPort is the UDP port of every node's WireGuard device.
	WireGuardPort = 51820
	// ProbePort is the UDP port of the probe responder.
	ProbePort = 7474
	// ProbeMagic starts every probe: ProbeMagic followed by 8 bytes, echoed
	// back unchanged.
	ProbeMagic = "ATLP"

	bbName = "atl-bb"
	wgName = "atl-wg"
	// mtu is the 1500 byte underlay minus the WireGuard overhead over IPv6
	// (40 IP + 8 UDP + 32 WireGuard): 1420. Encapsulated container packets
	// need 1329 + 36 = 1365.
	mtu       = 1420
	keepalive = 25 * time.Second
	// routeProtocol marks the backbone routes in the main table, so stale
	// ones are found after a restart.
	routeProtocol = netlink.RouteProtocol(0xa7)
)

// Config is a node's backbone identity.
type Config struct {
	BackboneIP netip.Addr
	PrivateKey wgtypes.Key
}

// Backbone is the node side of the backbone.
type Backbone struct {
	cfg   Config
	nl    *netlink.Handle
	wg    *wgctrl.Client
	wgIdx int
	// responder answers probes; prober sends them and reads the replies.
	responder, prober *net.UDPConn
	done              chan struct{}
	running           sync.WaitGroup

	mu      sync.Mutex
	peers   []*peer
	nodes   map[netip.Addr]datapath.Node
	targets map[netip.AddrPort]*target
	relays  map[relayKey]*net.UDPConn
}

// Open sets up atl-bb and atl-wg (keeping existing devices and peers, so a
// restarted agent does not interrupt traffic) and starts the probe responder
// and prober. The netlink and WireGuard sockets are opened in the caller's
// network namespace.
func Open(cfg Config) (_ *Backbone, err error) {
	if !cfg.BackboneIP.Is4() {
		return nil, fmt.Errorf("backbone IP %s is not IPv4", cfg.BackboneIP)
	}
	b := &Backbone{cfg: cfg, done: make(chan struct{}), relays: map[relayKey]*net.UDPConn{}}
	defer func() {
		if err != nil {
			b.Close()
		}
	}()
	if b.nl, err = netlink.NewHandle(); err != nil {
		return nil, err
	}
	if b.wg, err = wgctrl.New(); err != nil {
		return nil, err
	}
	if err = b.setup(); err != nil {
		return nil, fmt.Errorf("set up backbone devices: %w", err)
	}
	if b.responder, err = listenUDP(ProbePort); err != nil {
		return nil, err
	}
	if b.prober, err = net.ListenUDP("udp", &net.UDPAddr{}); err != nil {
		return nil, err
	}
	b.running.Go(func() { serveProbes(b.responder) })
	b.running.Go(b.readProbes)
	b.running.Go(b.probeLoop)
	return b, nil
}

func (b *Backbone) setup() error {
	bb, err := b.link(&netlink.Dummy{LinkAttrs: netlink.LinkAttrs{Name: bbName}})
	if err != nil {
		return err
	}
	own := &net.IPNet{IP: b.cfg.BackboneIP.AsSlice(), Mask: net.CIDRMask(32, 32)}
	if err := b.nl.AddrAdd(bb, &netlink.Addr{IPNet: own}); err != nil && !errors.Is(err, os.ErrExist) {
		return err
	}
	addrs, err := b.nl.AddrList(bb, syscall.AF_INET)
	if err != nil {
		return err
	}
	for _, a := range addrs {
		if !a.IP.Equal(own.IP) {
			if err := b.nl.AddrDel(bb, &a); err != nil {
				return err
			}
		}
	}
	wg, err := b.link(&netlink.Wireguard{LinkAttrs: netlink.LinkAttrs{Name: wgName, MTU: mtu}})
	if err != nil {
		return err
	}
	b.wgIdx = wg.Attrs().Index
	// The kernel keeps the sessions when key and port are unchanged.
	port := WireGuardPort
	return errors.Join(
		b.nl.LinkSetMTU(wg, mtu),
		b.wg.ConfigureDevice(wgName, wgtypes.Config{PrivateKey: &b.cfg.PrivateKey, ListenPort: &port}),
		b.nl.LinkSetUp(bb),
		b.nl.LinkSetUp(wg),
	)
}

// link returns the device named like l, creating it when missing.
func (b *Backbone) link(l netlink.Link) (netlink.Link, error) {
	if err := b.nl.LinkAdd(l); err != nil && !errors.Is(err, os.ErrExist) {
		return nil, fmt.Errorf("create %s: %w", l.Attrs().Name, err)
	}
	got, err := b.nl.LinkByName(l.Attrs().Name)
	if err == nil && got.Type() != l.Type() {
		err = fmt.Errorf("%s is a %s device, not %s", l.Attrs().Name, got.Type(), l.Type())
	}
	return got, err
}

// Close stops probing and relaying. Devices, peers and routes stay, so
// traffic keeps flowing while the agent restarts.
func (b *Backbone) Close() error {
	close(b.done)
	b.mu.Lock()
	conns := []*net.UDPConn{b.responder, b.prober}
	for _, c := range b.relays {
		conns = append(conns, c)
	}
	b.relays = nil
	b.mu.Unlock()
	for _, c := range conns {
		if c != nil {
			c.Close()
		}
	}
	b.running.Wait()
	if b.nl != nil {
		b.nl.Close()
	}
	if b.wg != nil {
		return b.wg.Close()
	}
	return nil
}

// PublicKey is the node's WireGuard public key.
func (b *Backbone) PublicKey() string {
	return b.cfg.PrivateKey.PublicKey().String()
}

// peer is a validated v1.Peer.
type peer struct {
	node string
	ip   netip.Addr // backbone IP
	path v1.PathType
	key  wgtypes.Key
	// WireGuard endpoint; invalid means learned from the peer's handshakes.
	endpoint   netip.AddrPort
	via        netip.Addr // UNDERLAY next hop
	keepalive  bool
	candidates []netip.AddrPort
}

func parsePeer(in *v1.Peer) (*peer, error) {
	p := &peer{node: in.GetNode(), path: in.GetPathType(), keepalive: in.GetKeepalive()}
	var err error
	if p.ip, err = netip.ParseAddr(in.GetBackboneIp()); err == nil && !p.ip.Is4() {
		err = fmt.Errorf("backbone IP %s is not IPv4", p.ip)
	}
	switch p.path {
	case v1.PathType_PATH_TYPE_UNDERLAY:
		var e error
		p.via, e = netip.ParseAddr(in.GetEndpoint())
		err = errors.Join(err, e)
	case v1.PathType_PATH_TYPE_WIREGUARD_UNDERLAY, v1.PathType_PATH_TYPE_WIREGUARD_DIRECT, v1.PathType_PATH_TYPE_WIREGUARD_RELAY:
		var e error
		p.key, e = wgtypes.ParseKey(in.GetPublicKey())
		err = errors.Join(err, e)
		if in.GetEndpoint() != "" {
			p.endpoint, e = netip.ParseAddrPort(in.GetEndpoint())
			err = errors.Join(err, e)
		}
	default:
		err = errors.Join(err, fmt.Errorf("unknown path type %s", p.path))
	}
	for _, c := range in.GetCandidates() {
		ap, e := netip.ParseAddrPort(c)
		err = errors.Join(err, e)
		p.candidates = append(p.candidates, ap)
	}
	if err != nil {
		return nil, fmt.Errorf("peer %s: %w", p.node, err)
	}
	return p, nil
}

func (p *peer) wireguard() bool { return p.path != v1.PathType_PATH_TYPE_UNDERLAY }

// SetPeers makes the WireGuard peers, backbone routes and probe targets
// match peers. Unchanged peers and routes are not touched. Invalid peers are
// skipped and reported in the error; the valid ones are still applied.
func (b *Backbone) SetPeers(in []*v1.Peer) error {
	var errs []error
	var peers []*peer
	ips, keys := map[netip.Addr]bool{}, map[wgtypes.Key]bool{}
	for _, v := range in {
		p, err := parsePeer(v)
		if err == nil && (ips[p.ip] || p.wireguard() && keys[p.key]) {
			err = fmt.Errorf("peer %s: duplicate backbone IP or public key", p.node)
		}
		if err != nil {
			errs = append(errs, err)
			continue
		}
		ips[p.ip], keys[p.key] = true, p.wireguard()
		peers = append(peers, p)
	}

	b.mu.Lock()
	defer b.mu.Unlock()
	dev, err := b.wg.Device(wgName)
	if err == nil {
		if cfg := wgConfig(peers, dev.Peers, b.peers); len(cfg) > 0 {
			err = b.wg.ConfigureDevice(wgName, wgtypes.Config{Peers: cfg})
		}
	}
	errs = append(errs, err)

	var want []netlink.Route
	b.nodes = map[netip.Addr]datapath.Node{}
	for _, p := range peers {
		r, n, err := b.route(p)
		if err != nil {
			errs = append(errs, fmt.Errorf("peer %s: %w", p.node, err))
			continue
		}
		want = append(want, r)
		b.nodes[p.ip] = n
	}
	have, err := b.nl.RouteListFiltered(syscall.AF_INET, &netlink.Route{Protocol: routeProtocol}, netlink.RT_FILTER_PROTOCOL)
	errs = append(errs, err)
	if err == nil {
		replace, del := routeChanges(want, have)
		for _, r := range del {
			errs = append(errs, b.nl.RouteDel(&r))
		}
		for _, r := range replace {
			errs = append(errs, b.nl.RouteReplace(&r))
		}
	}

	b.peers = peers
	b.setTargets()
	return errors.Join(errs...)
}

// wgConfig returns the changes that turn the device's peers into want. An
// endpoint is only set when it is new or the Manager changed it since prev:
// WireGuard roams to the source of authenticated packets, and setting the
// same endpoint again would undo a NAT rebinding it followed.
func wgConfig(want []*peer, have []wgtypes.Peer, prev []*peer) []wgtypes.PeerConfig {
	current := map[wgtypes.Key]wgtypes.Peer{}
	for _, h := range have {
		current[h.PublicKey] = h
	}
	set := map[wgtypes.Key]netip.AddrPort{}
	for _, p := range prev {
		set[p.key] = p.endpoint
	}
	var out []wgtypes.PeerConfig
	for _, p := range want {
		if !p.wireguard() {
			continue
		}
		h, exists := current[p.key]
		delete(current, p.key)
		c := wgtypes.PeerConfig{PublicKey: p.key}
		allowed := net.IPNet{IP: p.ip.AsSlice(), Mask: net.CIDRMask(32, 32)}
		if len(h.AllowedIPs) != 1 || h.AllowedIPs[0].String() != allowed.String() {
			c.ReplaceAllowedIPs, c.AllowedIPs = true, []net.IPNet{allowed}
		}
		ka := time.Duration(0)
		if p.keepalive {
			ka = keepalive
		}
		if !exists || h.PersistentKeepaliveInterval != ka {
			c.PersistentKeepaliveInterval = &ka
		}
		if p.endpoint.IsValid() && (!exists || set[p.key] != p.endpoint) &&
			(h.Endpoint == nil || unmap(h.Endpoint.AddrPort()) != p.endpoint) {
			c.Endpoint = net.UDPAddrFromAddrPort(p.endpoint)
		}
		if !exists || c.ReplaceAllowedIPs || c.PersistentKeepaliveInterval != nil || c.Endpoint != nil {
			out = append(out, c)
		}
	}
	for key := range current {
		out = append(out, wgtypes.PeerConfig{PublicKey: key, Remove: true})
	}
	return out
}

// route returns the kernel route to p's backbone IP and p's datapath entry.
// Routes carry the node's backbone IP as source, so host processes (probes)
// talk backbone to backbone and pass the peer's WireGuard AllowedIPs.
func (b *Backbone) route(p *peer) (netlink.Route, datapath.Node, error) {
	r := netlink.Route{
		Dst:      &net.IPNet{IP: p.ip.AsSlice(), Mask: net.CIDRMask(32, 32)},
		Src:      b.cfg.BackboneIP.AsSlice(),
		Protocol: routeProtocol,
	}
	if p.wireguard() {
		r.LinkIndex = b.wgIdx
		return r, datapath.Node{Path: datapath.PathWireGuard, Ifindex: b.wgIdx}, nil
	}
	// The next hop must be on a directly connected underlay: a router in
	// between does not know backbone IPs.
	via, err := b.nl.RouteGet(p.via.AsSlice())
	if err != nil {
		return r, datapath.Node{}, err
	}
	if len(via) == 0 || via[0].Gw != nil {
		return r, datapath.Node{}, fmt.Errorf("next hop %s is not on a directly connected underlay", p.via)
	}
	r.LinkIndex, r.Gw = via[0].LinkIndex, p.via.AsSlice()
	return r, datapath.Node{Path: datapath.PathUnderlay, Ifindex: via[0].LinkIndex}, nil
}

// routeChanges returns the routes of want that differ from have, and the
// routes of have whose destination is not wanted.
func routeChanges(want, have []netlink.Route) (replace, del []netlink.Route) {
	current := map[string]netlink.Route{}
	for _, r := range have {
		current[r.Dst.String()] = r
	}
	for _, r := range want {
		h, ok := current[r.Dst.String()]
		delete(current, r.Dst.String())
		if !ok || h.LinkIndex != r.LinkIndex || !h.Gw.Equal(r.Gw) || !h.Src.Equal(r.Src) {
			replace = append(replace, r)
		}
	}
	for _, r := range have {
		if _, ok := current[r.Dst.String()]; ok {
			del = append(del, r)
		}
	}
	return replace, del
}

// Nodes are the peers for the datapath nodes map, by backbone IP: the path
// and the device their packets arrive on.
func (b *Backbone) Nodes() map[netip.Addr]datapath.Node {
	b.mu.Lock()
	defer b.mu.Unlock()
	return maps.Clone(b.nodes)
}

// Health reports every peer: up and RTT from probes of its backbone IP over
// the path, the WireGuard endpoint of direct peers (a NAT mapping when the
// peer is behind NAT) and the candidates that answered probes.
func (b *Backbone) Health() []*v1.PeerState {
	endpoints := map[wgtypes.Key]netip.AddrPort{}
	b.mu.Lock()
	defer b.mu.Unlock()
	if dev, err := b.wg.Device(wgName); err == nil {
		for _, p := range dev.Peers {
			if p.Endpoint != nil {
				endpoints[p.PublicKey] = unmap(p.Endpoint.AddrPort())
			}
		}
	}
	return health(b.peers, b.targets, endpoints, time.Now())
}

func unmap(ap netip.AddrPort) netip.AddrPort {
	return netip.AddrPortFrom(ap.Addr().Unmap(), ap.Port())
}
