// Package endpoint plumbs routing domains and container interfaces on a node.
//
// A routing domain is a VRF device atl-vrf<domain> with its own routing table
// (1000 + zone) and a dummy device atl-tx<domain> enslaved to it. The table
// holds:
//
//   - a /32 and /128 route to the host veth of every local container
//   - one route per remote prefix to atl-tx (SetRemote), where to_remote
//     encapsulates the packet
//   - with Egress, copies of the host's default routes (the leak to the uplink)
//   - an unreachable default route with the lowest priority, so a lookup never
//     falls through to the host's tables
//
// A container is a veth pair: eth0 in its network namespace, atl<suffix> on the
// host enslaved to the VRF. No ARP or NDP is needed in either direction:
// neighbor entries are static on both sides.
package endpoint

import (
	"fmt"
	"net"
	"net/netip"
)

// MTU of container interfaces: the WireGuard MTU (1420) minus the encapsulation
// overhead (36) is 1384; the rest is headroom.
const MTU = 1329

// DNS4 and DNS6 are the node's DNS addresses, present on every VRF device.
var (
	DNS4 = netip.MustParseAddr("169.254.1.53")
	DNS6 = netip.MustParseAddr("fd00:a7e1::53")
)

// Domain is a routing domain on the node.
type Domain struct {
	ID     uint32 // namespace ID of a Private domain, datapath.DefaultDomain for the Default domain
	Zone   uint16 // node-local conntrack zone (1..65535); also selects the routing table
	Egress bool   // internet egress through the host's default routes
}

// Links are the interface indexes of a routing domain.
type Links struct{ VRF, Tx int }

// Container is the network interface of a container.
type Container struct {
	HostName   string // host side veth: "atl" + a suffix chosen by the caller, at most 15 bytes
	NetNS      string // path of the container's network namespace
	Domain     uint32
	IPv4, IPv6 netip.Addr
}

// MAC is the container MAC derived from its IPv4 address: 02:a7 and the four
// address bytes.
func MAC(ipv4 netip.Addr) net.HardwareAddr {
	a := ipv4.As4()
	return net.HardwareAddr{0x02, 0xa7, a[0], a[1], a[2], a[3]}
}

func vrfName(domain uint32) string { return fmt.Sprintf("atl-vrf%d", domain) }

func txName(domain uint32) string { return fmt.Sprintf("atl-tx%d", domain) }
