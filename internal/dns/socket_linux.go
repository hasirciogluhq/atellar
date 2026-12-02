package dns

import (
	"errors"
	"net"
	"syscall"

	"github.com/vishvananda/netlink"
	"golang.org/x/sys/unix"
)

// freebind lets the sockets bind 169.254.1.53 and fd00:a7e1::53 in the
// default VRF although only the VRF devices have them. With
// udp/tcp_l3mdev_accept=1 they then get the queries of every VRF.
func freebind(network, _ string, c syscall.RawConn) error {
	var err error
	cerr := c.Control(func(fd uintptr) {
		if network == "udp6" || network == "tcp6" {
			err = unix.SetsockoptInt(int(fd), unix.SOL_IPV6, unix.IPV6_FREEBIND, 1)
		} else {
			err = unix.SetsockoptInt(int(fd), unix.SOL_IP, unix.IP_FREEBIND, 1)
		}
	})
	if cerr != nil {
		return cerr
	}
	return err
}

// peers finds the host veth a TCP connection came from. An accepted socket
// only knows the VRF: tcp_l3mdev_accept binds it to the VRF device, and
// IP_PKTOPTIONS also reports the VRF for IPv4 (IPV6_2292PKTOPTIONS would
// report the veth, but only for IPv6). Addresses are unique inside a
// routing domain and the agent routes each container's /32 and /128 to its
// veth, so the route to the peer in that VRF names the veth.
type peers struct {
	nl *netlink.Handle
}

// newPeers opens a netlink socket in the calling thread's network
// namespace.
func newPeers() (*peers, error) {
	h, err := netlink.NewHandle(unix.NETLINK_ROUTE)
	if err != nil {
		return nil, err
	}
	return &peers{nl: h}, nil
}

func (p *peers) veth(c *net.TCPConn) (int, error) {
	raw, err := c.SyscallConn()
	if err != nil {
		return 0, err
	}
	var vrf int
	cerr := raw.Control(func(fd uintptr) {
		vrf, err = unix.GetsockoptInt(int(fd), unix.SOL_SOCKET, unix.SO_BINDTOIFINDEX)
	})
	if cerr != nil || err != nil || vrf == 0 {
		return 0, errors.Join(cerr, err)
	}
	routes, err := p.nl.RouteGetWithOptions(c.RemoteAddr().(*net.TCPAddr).IP, &netlink.RouteGetOptions{OifIndex: vrf})
	if err != nil || len(routes) == 0 {
		return 0, err
	}
	return routes[0].LinkIndex, nil
}

func (p *peers) close() {
	p.nl.Close()
}
