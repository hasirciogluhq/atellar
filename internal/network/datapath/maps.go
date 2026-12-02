package datapath

import (
	"encoding/binary"
	"errors"
	"fmt"
	"net"
	"net/netip"
	"path/filepath"

	"github.com/cilium/ebpf"
)

// Endpoint is a container on this node, keyed by its host veth ifindex.
type Endpoint struct {
	NamespaceID uint32
	IPv4        netip.Addr
	IPv6        netip.Addr
	MAC         net.HardwareAddr
	Bandwidth   uint64 // egress limit in bytes per second, 0 = unlimited
}

// Namespace says where decapsulated packets of a namespace go.
type Namespace struct {
	TxIfindex int    // the atl-tx device of the namespace's domain
	Zone      uint16 // the domain's conntrack zone
	Stack     bool   // decapsulate through the stack (Default namespaces)
}

// Route sends a remote prefix to the node hosting it.
type Route struct {
	Node        netip.Addr // backbone IP
	NamespaceID uint32
}

// Path is how encapsulated packets reach a node.
type Path uint8

const (
	PathWireGuard = Path(backbonePathTypePATH_WIREGUARD)
	PathUnderlay  = Path(backbonePathTypePATH_UNDERLAY) // trusted underlay
)

// Node is a known peer node.
type Node struct {
	Path    Path
	Ifindex int // the device its packets must arrive on
}

// Service is a vip Service address in a routing domain.
type Service struct {
	DomainID uint32
	Proto    uint8 // IPPROTO_TCP or IPPROTO_UDP
	Addr     netip.AddrPort
}

func (d *Datapath) SetEndpoint(ifindex int, e Endpoint) error {
	if !e.IPv4.Is4() || !e.IPv6.Is6() || e.IPv6.Is4In6() || len(e.MAC) != 6 {
		return fmt.Errorf("invalid endpoint %+v", e)
	}
	v := containerEndpoint{NamespaceId: e.NamespaceID, Ipv4: e.IPv4.As4(), Ipv6: e.IPv6.As16(), Bandwidth: e.Bandwidth}
	copy(v.Mac[:], e.MAC)
	return d.container.EndpointsLocal.Put(uint32(ifindex), &v)
}

func (d *Datapath) DeleteEndpoint(ifindex int) error {
	return remove(d.container.EndpointsLocal, uint32(ifindex))
}

// SetDomain maps an atl-tx or VRF device to its routing domain.
func (d *Datapath) SetDomain(ifindex int, domainID uint32) error {
	return d.container.Domains.Put(uint32(ifindex), domainID)
}

func (d *Datapath) DeleteDomain(ifindex int) error {
	return remove(d.container.Domains, uint32(ifindex))
}

func (d *Datapath) SetNamespace(id uint32, ns Namespace) error {
	v := backboneVrf{TxIfindex: uint32(ns.TxIfindex), Zone: ns.Zone}
	if ns.Stack {
		v.Flags = 1 // NS_STACK
	}
	return d.container.NsVrf.Put(id, &v)
}

func (d *Datapath) DeleteNamespace(id uint32) error {
	return remove(d.container.NsVrf, id)
}

func (d *Datapath) SetRoute(domainID uint32, p netip.Prefix, r Route) error {
	if !r.Node.Is4() {
		return fmt.Errorf("node %s is not IPv4", r.Node)
	}
	k, err := remoteKey(domainID, p)
	if err != nil {
		return err
	}
	return d.container.Remote.Put(&k, &backboneRoute{Node: r.Node.As4(), NamespaceId: r.NamespaceID})
}

func (d *Datapath) DeleteRoute(domainID uint32, p netip.Prefix) error {
	k, err := remoteKey(domainID, p)
	if err != nil {
		return err
	}
	return remove(d.container.Remote, &k)
}

// remoteKey stores IPv4 prefixes IPv4-mapped; the prefix length also covers
// the 32 bits of the domain ID.
func remoteKey(domainID uint32, p netip.Prefix) (backboneRemoteKey, error) {
	if !p.IsValid() {
		return backboneRemoteKey{}, fmt.Errorf("invalid prefix %s", p)
	}
	p = p.Masked()
	bits := 32 + p.Bits()
	if p.Addr().Is4() {
		bits += 96
	}
	return backboneRemoteKey{Prefixlen: uint32(bits), DomainId: domainID, Addr: p.Addr().As16()}, nil
}

func (d *Datapath) SetNode(backboneIP netip.Addr, n Node) error {
	if !backboneIP.Is4() {
		return fmt.Errorf("node %s is not IPv4", backboneIP)
	}
	return d.container.Nodes.Put(backboneIP.As4(), &backboneNode{IngressIfindex: uint32(n.Ifindex), Path: backbonePathType(n.Path)})
}

func (d *Datapath) DeleteNode(backboneIP netip.Addr) error {
	if !backboneIP.Is4() {
		return fmt.Errorf("node %s is not IPv4", backboneIP)
	}
	return remove(d.container.Nodes, backboneIP.As4())
}

// SetCgroupDomain puts the sockets of a container cgroup into a routing domain.
func (d *Datapath) SetCgroupDomain(cgroupID uint64, domainID uint32) error {
	return d.container.CgroupDomain.Put(cgroupID, domainID)
}

func (d *Datapath) DeleteCgroupDomain(cgroupID uint64) error {
	return remove(d.container.CgroupDomain, cgroupID)
}

// SetService sets the backends of a vip Service. A connection gets a random
// local backend, or a random remote one when there is no local backend.
func (d *Datapath) SetService(s Service, local, remote []netip.AddrPort) error {
	backends := append(append([]netip.AddrPort(nil), local...), remote...)
	if len(backends) > 0xffff {
		return fmt.Errorf("service %v: too many backends", s)
	}
	for _, b := range backends {
		if b.Addr().Unmap().Is4() != s.Addr.Addr().Unmap().Is4() {
			return fmt.Errorf("service %v: backend %v has another address family", s, b)
		}
	}
	m := d.sock.Services
	k := serviceKey(s)
	var old sockSvcValue
	if err := m.Lookup(&k, &old); err != nil && !errors.Is(err, ebpf.ErrKeyNotExist) {
		return err
	}
	// Backends first, then the count, then stale slots, so a concurrent
	// connect only ever picks a valid backend.
	for i, b := range backends {
		k.Slot = uint32(i + 1)
		if err := m.Put(&k, &sockSvcValue{Addr: b.Addr().As16(), Port: be16(b.Port())}); err != nil {
			return err
		}
	}
	k.Slot = 0
	if err := m.Put(&k, &sockSvcValue{Count: uint16(len(backends)), Local: uint16(len(local))}); err != nil {
		return err
	}
	return removeSlots(m, k, len(backends)+1, int(old.Count))
}

func (d *Datapath) DeleteService(s Service) error {
	m := d.sock.Services
	k := serviceKey(s)
	var old sockSvcValue
	if err := m.Lookup(&k, &old); err != nil {
		if errors.Is(err, ebpf.ErrKeyNotExist) {
			return nil
		}
		return err
	}
	return removeSlots(m, k, 0, int(old.Count))
}

func serviceKey(s Service) sockSvcKey {
	return sockSvcKey{DomainId: s.DomainID, Addr: s.Addr.Addr().As16(), Port: be16(s.Addr.Port()), Proto: s.Proto}
}

// removeSlots deletes the service slots from..to of k.
func removeSlots(m *ebpf.Map, k sockSvcKey, from, to int) error {
	for i := from; i <= to; i++ {
		k.Slot = uint32(i)
		if err := remove(m, &k); err != nil {
			return err
		}
	}
	return nil
}

// Endpoints is read-only access to the agent's pinned endpoints_local map for
// processes that identify containers by interface, such as the DNS server.
type Endpoints struct {
	m *ebpf.Map
}

func OpenEndpoints(pinDir string) (*Endpoints, error) {
	m, err := ebpf.LoadPinnedMap(filepath.Join(mapDir(pinDir), "endpoints_local"), &ebpf.LoadPinOptions{ReadOnly: true})
	if err != nil {
		return nil, err
	}
	return &Endpoints{m: m}, nil
}

// Lookup returns the endpoint of a host veth; ok is false if there is none.
func (e *Endpoints) Lookup(ifindex int) (ep Endpoint, ok bool, err error) {
	var v containerEndpoint
	if err := e.m.Lookup(uint32(ifindex), &v); err != nil {
		if errors.Is(err, ebpf.ErrKeyNotExist) {
			return Endpoint{}, false, nil
		}
		return Endpoint{}, false, err
	}
	return Endpoint{
		NamespaceID: v.NamespaceId,
		IPv4:        netip.AddrFrom4(v.Ipv4),
		IPv6:        netip.AddrFrom16(v.Ipv6),
		MAC:         net.HardwareAddr(v.Mac[:]),
		Bandwidth:   v.Bandwidth,
	}, true, nil
}

func (e *Endpoints) Close() error {
	return e.m.Close()
}

// remove deletes a key; a missing key is not an error, so deletes can be repeated.
func remove(m *ebpf.Map, key any) error {
	if err := m.Delete(key); err != nil && !errors.Is(err, ebpf.ErrKeyNotExist) {
		return err
	}
	return nil
}

// be16 converts between host and network byte order.
func be16(v uint16) uint16 {
	var b [2]byte
	binary.BigEndian.PutUint16(b[:], v)
	return binary.NativeEndian.Uint16(b[:])
}
