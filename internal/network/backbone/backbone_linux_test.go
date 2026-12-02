package backbone

import (
	"bytes"
	"fmt"
	"net"
	"net/netip"
	"os"
	"runtime"
	"syscall"
	"testing"
	"time"

	"github.com/google/nftables"
	"github.com/google/nftables/expr"
	"github.com/vishvananda/netlink"
	"golang.org/x/sys/unix"
	"golang.zx2c4.com/wireguard/wgctrl/wgtypes"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/network/datapath"
)

// The integration test builds nodes as network namespaces connected by
// veths and needs root and kernel WireGuard:
//
//	A ==pa/pb 10.0.0.0/24 (public)== B        direct WireGuard
//	A ==ua/ub 192.168.1.0/24 (underlay)== B   trusted underlay
//	C 192.168.10.2 --\
//	                  N (masquerade) 10.9.0.254 == 10.9.0.3 R (relay)
//	D 192.168.20.2 --/
//
// C and D reach only R, both from the same NAT address.

// in runs f on a fresh thread in the network namespace fd; the thread is
// discarded afterwards.
func in(t *testing.T, fd int, f func() error) {
	t.Helper()
	errc := make(chan error)
	go func() {
		runtime.LockOSThread() // never unlocked: the thread ends with the goroutine
		if err := unix.Setns(fd, unix.CLONE_NEWNET); err != nil {
			errc <- err
			return
		}
		errc <- f()
	}()
	if err := <-errc; err != nil {
		t.Fatal(err)
	}
}

// newNS creates a network namespace with lo up.
func newNS(t *testing.T) int {
	t.Helper()
	fdc := make(chan int)
	errc := make(chan error, 1)
	go func() {
		runtime.LockOSThread()
		fd, err := -1, unix.Unshare(unix.CLONE_NEWNET)
		if err == nil {
			fd, err = unix.Open("/proc/thread-self/ns/net", unix.O_RDONLY|unix.O_CLOEXEC, 0)
		}
		if err == nil {
			var lo netlink.Link
			if lo, err = netlink.LinkByName("lo"); err == nil {
				err = netlink.LinkSetUp(lo)
			}
		}
		errc <- err
		fdc <- fd
	}()
	if err := <-errc; err != nil {
		t.Fatal(err)
	}
	fd := <-fdc
	t.Cleanup(func() { unix.Close(fd) })
	return fd
}

// veth connects namespaces x and y with addresses ax and ay (with prefix).
func veth(t *testing.T, x int, nx, ax string, y int, ny, ay string) {
	t.Helper()
	in(t, x, func() error {
		return netlink.LinkAdd(&netlink.Veth{LinkAttrs: netlink.LinkAttrs{Name: nx}, PeerName: ny, PeerNamespace: netlink.NsFd(y)})
	})
	up := func(name, addr string) func() error {
		return func() error {
			l, err := netlink.LinkByName(name)
			if err != nil {
				return err
			}
			a, err := netlink.ParseAddr(addr)
			if err != nil {
				return err
			}
			if err := netlink.AddrAdd(l, a); err != nil {
				return err
			}
			return netlink.LinkSetUp(l)
		}
	}
	in(t, x, up(nx, ax))
	in(t, y, up(ny, ay))
}

func defaultRoute(t *testing.T, fd int, gw string) {
	t.Helper()
	in(t, fd, func() error { return netlink.RouteAdd(&netlink.Route{Gw: net.ParseIP(gw)}) })
}

func ifindex(t *testing.T, fd int, name string) int {
	t.Helper()
	var idx int
	in(t, fd, func() error {
		l, err := netlink.LinkByName(name)
		if err == nil {
			idx = l.Attrs().Index
		}
		return err
	})
	return idx
}

// masquerade makes namespace fd a NAT router towards oif.
func masquerade(t *testing.T, fd int, oif string) {
	t.Helper()
	in(t, fd, func() error { return os.WriteFile("/proc/sys/net/ipv4/ip_forward", []byte("1"), 0) })
	c, err := nftables.New(nftables.WithNetNSFd(fd))
	if err != nil {
		t.Fatal(err)
	}
	tbl := c.AddTable(&nftables.Table{Family: nftables.TableFamilyIPv4, Name: "nat"})
	ch := c.AddChain(&nftables.Chain{Name: "post", Table: tbl, Type: nftables.ChainTypeNAT,
		Hooknum: nftables.ChainHookPostrouting, Priority: nftables.ChainPriorityNATSource})
	name := make([]byte, unix.IFNAMSIZ)
	copy(name, oif)
	c.AddRule(&nftables.Rule{Table: tbl, Chain: ch, Exprs: []expr.Any{
		&expr.Meta{Key: expr.MetaKeyOIFNAME, Register: 1},
		&expr.Cmp{Op: expr.CmpOpEq, Register: 1, Data: name},
		&expr.Masq{},
	}})
	if err := c.Flush(); err != nil {
		t.Fatal(err)
	}
}

type node struct {
	*Backbone
	fd  int
	ip  netip.Addr
	key wgtypes.Key
}

func open(t *testing.T, fd int, ip string) *node {
	t.Helper()
	priv, err := wgtypes.GeneratePrivateKey()
	if err != nil {
		t.Fatal(err)
	}
	n := &node{fd: fd, ip: netip.MustParseAddr(ip), key: priv.PublicKey()}
	in(t, fd, func() (err error) {
		n.Backbone, err = Open(Config{BackboneIP: n.ip, PrivateKey: priv})
		return err
	})
	t.Cleanup(func() { n.Close() })
	return n
}

// peer describes n as a peer of another node.
func (n *node) peer(path v1.PathType, endpoint string, keepalive bool, candidates ...string) *v1.Peer {
	return &v1.Peer{Node: n.ip.String(), BackboneIp: n.ip.String(), PublicKey: n.key.String(), PathType: path,
		Endpoint: endpoint, Keepalive: keepalive, Candidates: candidates}
}

func (n *node) setPeers(t *testing.T, peers ...*v1.Peer) {
	t.Helper()
	if err := n.SetPeers(peers); err != nil {
		t.Fatal(err)
	}
}

func (n *node) state(t *testing.T, peer *node) *v1.PeerState {
	t.Helper()
	for _, s := range n.Health() {
		if s.Node == peer.ip.String() {
			return s
		}
	}
	return nil
}

func (n *node) wgPeers(t *testing.T) []wgtypes.Peer {
	t.Helper()
	dev, err := n.wg.Device(wgName)
	if err != nil {
		t.Fatal(err)
	}
	return dev.Peers
}

func (n *node) routes(t *testing.T) []netlink.Route {
	t.Helper()
	rs, err := n.nl.RouteListFiltered(syscall.AF_INET, &netlink.Route{Protocol: routeProtocol}, netlink.RT_FILTER_PROTOCOL)
	if err != nil {
		t.Fatal(err)
	}
	return rs
}

func eventually(t *testing.T, what string, f func() bool) {
	t.Helper()
	deadline := time.Now().Add(30 * time.Second)
	for !f() {
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for %s", what)
		}
		time.Sleep(100 * time.Millisecond)
	}
}

// send sends one encapsulation-like datagram from src's backbone IP to
// dst's on UDP 7472 and checks it arrives from src's backbone IP.
func send(t *testing.T, src, dst *node) {
	t.Helper()
	var conn *net.UDPConn
	in(t, dst.fd, func() (err error) {
		conn, err = net.ListenUDP("udp4", net.UDPAddrFromAddrPort(netip.AddrPortFrom(dst.ip, 7472)))
		return err
	})
	defer conn.Close()
	msg := []byte("\xa7\xe1\x01\x00encapsulated")
	in(t, src.fd, func() error {
		c, err := net.DialUDP("udp4", net.UDPAddrFromAddrPort(netip.AddrPortFrom(src.ip, 0)),
			net.UDPAddrFromAddrPort(netip.AddrPortFrom(dst.ip, 7472)))
		if err != nil {
			return err
		}
		defer c.Close()
		_, err = c.Write(msg)
		return err
	})
	buf := make([]byte, 64)
	_ = conn.SetReadDeadline(time.Now().Add(5 * time.Second))
	n, from, err := conn.ReadFromUDPAddrPort(buf)
	if err != nil || !bytes.Equal(buf[:n], msg) || from.Addr() != src.ip {
		t.Fatalf("got %q from %s, err %v", buf[:n], from, err)
	}
}

func TestBackbone(t *testing.T) {
	if os.Geteuid() != 0 {
		t.Skip("needs root")
	}
	nsA, nsB := newNS(t), newNS(t)
	veth(t, nsA, "pa", "10.0.0.1/24", nsB, "pb", "10.0.0.2/24")
	veth(t, nsA, "ua", "192.168.1.1/24", nsB, "ub", "192.168.1.2/24")
	a, b := open(t, nsA, "100.64.0.1"), open(t, nsB, "100.64.0.2")
	direct := v1.PathType_PATH_TYPE_WIREGUARD_DIRECT
	underlay := v1.PathType_PATH_TYPE_UNDERLAY

	t.Run("devices", func(t *testing.T) {
		in(t, nsA, func() error {
			wg, err := netlink.LinkByName(wgName)
			if err != nil {
				return err
			}
			bb, err := netlink.LinkByName(bbName)
			if err != nil {
				return err
			}
			addrs, err := netlink.AddrList(bb, netlink.FAMILY_V4)
			if err != nil {
				return err
			}
			if wg.Attrs().MTU != mtu || wg.Attrs().Flags&net.FlagUp == 0 || len(addrs) != 1 || addrs[0].IPNet.String() != "100.64.0.1/32" {
				return fmt.Errorf("wg %+v, bb addresses %v", wg.Attrs(), addrs)
			}
			return nil
		})
		dev, err := a.wg.Device(wgName)
		if err != nil || dev.ListenPort != WireGuardPort || dev.PublicKey.String() != a.PublicKey() {
			t.Fatalf("device %+v, err %v", dev, err)
		}
	})

	t.Run("wireguard direct", func(t *testing.T) {
		a.setPeers(t, b.peer(direct, "10.0.0.2:51820", false, "192.168.1.2:7474"))
		b.setPeers(t, a.peer(direct, "10.0.0.1:51820", false, "192.168.1.1:7474"))
		eventually(t, "A sees B up", func() bool {
			s := a.state(t, b)
			return s.GetUp() && len(s.GetReachable()) == 1
		})
		s := a.state(t, b)
		if s.RttMicros <= 0 || s.ObservedEndpoint != "10.0.0.2:51820" || s.Reachable[0] != "192.168.1.2:7474" {
			t.Fatalf("health %v", s)
		}
		wgA := ifindex(t, nsA, wgName)
		if got := a.Nodes(); len(got) != 1 || got[b.ip] != (datapath.Node{Path: datapath.PathWireGuard, Ifindex: wgA}) {
			t.Fatalf("nodes %v", got)
		}
		rs := a.routes(t)
		if len(rs) != 1 || rs[0].Dst.String() != "100.64.0.2/32" || rs[0].LinkIndex != wgA || rs[0].Gw != nil || !rs[0].Src.Equal(a.ip.AsSlice()) {
			t.Fatalf("routes %v", rs)
		}
		send(t, a, b)
	})

	t.Run("set peers again does not flap", func(t *testing.T) {
		before := a.wgPeers(t)
		if len(before) != 1 || before[0].LastHandshakeTime.IsZero() {
			t.Fatalf("peers %+v", before)
		}
		time.Sleep(1100 * time.Millisecond) // handshake times have second resolution
		for range 3 {
			a.setPeers(t, b.peer(direct, "10.0.0.2:51820", false, "192.168.1.2:7474"))
		}
		after := a.wgPeers(t)
		if len(after) != 1 || !after[0].LastHandshakeTime.Equal(before[0].LastHandshakeTime) ||
			after[0].Endpoint.String() != before[0].Endpoint.String() {
			t.Fatalf("peer changed: %+v -> %+v", before[0], after[0])
		}
	})

	t.Run("restart keeps peers and routes", func(t *testing.T) {
		before := a.wgPeers(t)
		if err := a.Close(); err != nil {
			t.Fatal(err)
		}
		in(t, nsA, func() (err error) {
			a.Backbone, err = Open(Config{BackboneIP: a.ip, PrivateKey: a.cfg.PrivateKey})
			return err
		})
		if len(a.routes(t)) != 1 {
			t.Fatalf("routes %v", a.routes(t))
		}
		a.setPeers(t, b.peer(direct, "10.0.0.2:51820", false, "192.168.1.2:7474"))
		after := a.wgPeers(t)
		if len(after) != 1 || !after[0].LastHandshakeTime.Equal(before[0].LastHandshakeTime) {
			t.Fatalf("peer changed: %+v -> %+v", before[0], after[0])
		}
		eventually(t, "A sees B up", func() bool { return a.state(t, b).GetUp() })
	})

	t.Run("probe reply from the probed address", func(t *testing.T) {
		in(t, nsA, func() error {
			l, err := netlink.LinkByName("pa")
			if err != nil {
				return err
			}
			return netlink.AddrAdd(l, &netlink.Addr{IPNet: &net.IPNet{IP: net.IPv4(10, 0, 0, 11), Mask: net.CIDRMask(24, 32)}})
		})
		in(t, nsB, func() error {
			c, err := net.ListenUDP("udp4", nil)
			if err != nil {
				return err
			}
			defer c.Close()
			msg := []byte(ProbeMagic + "abcdefgh")
			if _, err := c.WriteToUDPAddrPort(msg, netip.MustParseAddrPort("10.0.0.11:7474")); err != nil {
				return err
			}
			_ = c.SetReadDeadline(time.Now().Add(2 * time.Second))
			buf := make([]byte, 64)
			n, from, err := c.ReadFromUDPAddrPort(buf)
			if err != nil || !bytes.Equal(buf[:n], msg) || from.String() != "10.0.0.11:7474" {
				return fmt.Errorf("reply %q from %s, err %v", buf[:n], from, err)
			}
			return nil
		})
	})

	t.Run("underlay", func(t *testing.T) {
		a.setPeers(t, b.peer(underlay, "192.168.1.2", false, "192.168.1.2:7474"))
		b.setPeers(t, a.peer(underlay, "192.168.1.1", false, "192.168.1.1:7474"))
		if p := a.wgPeers(t); len(p) != 0 {
			t.Fatalf("WireGuard peers left: %+v", p)
		}
		ua := ifindex(t, nsA, "ua")
		if got := a.Nodes(); len(got) != 1 || got[b.ip] != (datapath.Node{Path: datapath.PathUnderlay, Ifindex: ua}) {
			t.Fatalf("nodes %v", got)
		}
		rs := a.routes(t)
		if len(rs) != 1 || rs[0].LinkIndex != ua || !rs[0].Gw.Equal(net.IPv4(192, 168, 1, 2)) {
			t.Fatalf("routes %v", rs)
		}
		send(t, a, b)
		eventually(t, "A sees B up", func() bool { return a.state(t, b).GetUp() })
	})

	t.Run("next hop not on link", func(t *testing.T) {
		err := a.SetPeers([]*v1.Peer{b.peer(underlay, "172.16.0.1", false)})
		if err == nil || len(a.Nodes()) != 0 || len(a.routes(t)) != 0 {
			t.Fatalf("err %v, nodes %v", err, a.Nodes())
		}
	})

	t.Run("removal and down", func(t *testing.T) {
		a.setPeers(t)
		if len(a.routes(t)) != 0 || len(a.wgPeers(t)) != 0 || len(a.Nodes()) != 0 || len(a.Health()) != 0 {
			t.Fatalf("left: routes %v, nodes %v, health %v", a.routes(t), a.Nodes(), a.Health())
		}
		// A has no route back to B any more, so B's probes go unanswered.
		eventually(t, "B sees A down", func() bool { return !b.state(t, a).GetUp() })
	})
}

func TestRelay(t *testing.T) {
	if os.Geteuid() != 0 {
		t.Skip("needs root")
	}
	nsC, nsD, nsN, nsR := newNS(t), newNS(t), newNS(t), newNS(t)
	veth(t, nsN, "nu", "10.9.0.254/24", nsR, "ru", "10.9.0.3/24")
	veth(t, nsC, "c0", "192.168.10.2/24", nsN, "nc", "192.168.10.1/24")
	veth(t, nsD, "d0", "192.168.20.2/24", nsN, "nd", "192.168.20.1/24")
	defaultRoute(t, nsC, "192.168.10.1")
	defaultRoute(t, nsD, "192.168.20.1")
	masquerade(t, nsN, "nu")
	c, d, r := open(t, nsC, "100.64.0.3"), open(t, nsD, "100.64.0.4"), open(t, nsR, "100.64.0.5")

	in(t, nsR, func() error {
		return r.SetRelays([]*v1.RelaySession{{Port: 51900, AIp: "10.9.0.254", BIp: "10.9.0.254"}})
	})
	relay := v1.PathType_PATH_TYPE_WIREGUARD_RELAY
	c.setPeers(t, d.peer(relay, "10.9.0.3:51900", true))
	d.setPeers(t, c.peer(relay, "10.9.0.3:51900", true))
	eventually(t, "C and D see each other up", func() bool { return c.state(t, d).GetUp() && d.state(t, c).GetUp() })
	for _, n := range []*node{c, d} {
		p := n.wgPeers(t)
		if len(p) != 1 || p[0].Endpoint.String() != "10.9.0.3:51900" || p[0].PersistentKeepaliveInterval != keepalive {
			t.Fatalf("peers %+v", p)
		}
		if s := n.Health()[0]; s.ObservedEndpoint != "" {
			t.Fatalf("relay endpoint reported: %v", s)
		}
	}
	send(t, c, d)

	// Removing the session stops the relay.
	in(t, nsR, func() error { return r.SetRelays(nil) })
	eventually(t, "C sees D down", func() bool { return !c.state(t, d).GetUp() })
}
