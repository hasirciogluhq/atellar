package datapath

import (
	"context"
	"encoding/binary"
	"net"
	"net/netip"
	"os"
	"path/filepath"
	"runtime"
	"testing"
	"time"

	"github.com/cilium/ebpf"
	"github.com/cilium/ebpf/link"
	"github.com/vishvananda/netlink"
	"golang.org/x/sys/unix"
)

// Tests run the programs with BPF_PROG_TEST_RUN in a private network
// namespace and bpffs; they need root.

const (
	actOK       = 0
	actShot     = 2
	actRedirect = 7
	loopback    = 1
)

var testBackbone = netip.MustParseAddr("100.64.0.1")

// skBuff mirrors struct __sk_buff, the test-run context.
type skBuff struct {
	Len, PktType, Mark, QueueMapping, Protocol, VlanPresent, VlanTci, VlanProto uint32
	Priority, IngressIfindex, Ifindex, TcIndex                                  uint32
	Cb                                                                          [5]uint32
	Hash, TcClassid, Data, DataEnd, NapiID, Family, RemoteIP4, LocalIP4         uint32
	RemoteIP6, LocalIP6                                                         [4]uint32
	RemotePort, LocalPort, DataMeta                                             uint32
	FlowKeys, Tstamp                                                            uint64
	WireLen, GsoSegs                                                            uint32
	Sk                                                                          uint64
	GsoSize                                                                     uint32
	_                                                                           [4]byte
	Hwtstamp                                                                    uint64
}

// testbed is a datapath in a fresh network namespace and bpffs.
type testbed struct {
	*Datapath
	netns int
}

// newTestbed creates the namespace on the test's thread, which stays locked
// to it and ends with the test.
func newTestbed(t *testing.T) *testbed {
	t.Helper()
	if os.Geteuid() != 0 {
		t.Skip("needs root")
	}
	runtime.LockOSThread()
	if err := unix.Unshare(unix.CLONE_NEWNET); err != nil {
		t.Fatal(err)
	}
	netns, err := unix.Open("/proc/thread-self/ns/net", unix.O_RDONLY|unix.O_CLOEXEC, 0)
	must(t, err)
	t.Cleanup(func() { unix.Close(netns) })
	lo, err := netlink.LinkByIndex(loopback)
	must(t, err)
	must(t, netlink.LinkSetUp(lo))
	// FIB lookups from an input interface need forwarding.
	must(t, os.WriteFile("/proc/sys/net/ipv4/ip_forward", []byte("1"), 0))
	must(t, os.WriteFile("/proc/sys/net/ipv6/conf/all/forwarding", []byte("1"), 0))

	dir := t.TempDir()
	must(t, unix.Mount("bpf", dir, "bpf", 0, ""))
	t.Cleanup(func() { unix.Unmount(dir, unix.MNT_DETACH) })
	d, err := Open(dir, testBackbone)
	must(t, err)
	t.Cleanup(func() { d.Close() })
	return &testbed{Datapath: d, netns: netns}
}

// run runs a subtest on a thread in the testbed's namespace (subtests get
// their own goroutine and thread).
func (tb *testbed) run(t *testing.T, name string, f func(t *testing.T)) {
	t.Run(name, func(t *testing.T) {
		runtime.LockOSThread()
		must(t, unix.Setns(tb.netns, unix.CLONE_NEWNET))
		f(t)
	})
}

func must(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

// flowRecorder collects flow records.
func flowRecorder(t *testing.T, d *testbed) <-chan Flow {
	ch := make(chan Flow, 1024)
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() {
		defer close(done)
		d.ReadFlows(ctx, func(f Flow) { ch <- f })
	}()
	t.Cleanup(func() { cancel(); <-done })
	return ch
}

// nextFlow returns the next record of kind, skipping others.
func nextFlow(t *testing.T, ch <-chan Flow, kind Kind) Flow {
	t.Helper()
	timeout := time.After(2 * time.Second)
	for {
		select {
		case f := <-ch:
			if f.Kind == kind {
				return f
			}
		case <-timeout:
			t.Fatalf("no flow record of kind %d", kind)
		}
	}
}

func addLink(t *testing.T, l netlink.Link) netlink.Link {
	t.Helper()
	must(t, netlink.LinkAdd(l))
	l, err := netlink.LinkByName(l.Attrs().Name)
	must(t, err)
	must(t, netlink.LinkSetUp(l))
	return l
}

func addRoute(t *testing.T, r *netlink.Route) {
	t.Helper()
	must(t, netlink.RouteAdd(r))
}

func prefix(s string) *net.IPNet {
	p := netip.MustParsePrefix(s)
	return &net.IPNet{IP: p.Addr().AsSlice(), Mask: net.CIDRMask(p.Bits(), p.Addr().BitLen())}
}

// Packet builders. Checksums are only filled where a program checks them.

func ether(dst, src net.HardwareAddr, proto uint16, payload []byte) []byte {
	b := append(append(append([]byte{}, dst...), src...), byte(proto>>8), byte(proto))
	return append(b, payload...)
}

func ipv4(src, dst string, proto uint8, payload []byte) []byte {
	h := make([]byte, 20)
	h[0] = 0x45
	binary.BigEndian.PutUint16(h[2:], uint16(20+len(payload)))
	h[8] = 64
	h[9] = proto
	s, d := netip.MustParseAddr(src).As4(), netip.MustParseAddr(dst).As4()
	copy(h[12:], s[:])
	copy(h[16:], d[:])
	binary.BigEndian.PutUint16(h[10:], checksum(h))
	return append(h, payload...)
}

func ipv6(src, dst string, next uint8, payload []byte) []byte {
	h := make([]byte, 40)
	h[0] = 0x60
	binary.BigEndian.PutUint16(h[4:], uint16(len(payload)))
	h[6] = next
	h[7] = 64
	s, d := netip.MustParseAddr(src).As16(), netip.MustParseAddr(dst).As16()
	copy(h[8:], s[:])
	copy(h[24:], d[:])
	return append(h, payload...)
}

func udp(sport, dport uint16, payload []byte) []byte {
	h := make([]byte, 8)
	binary.BigEndian.PutUint16(h, sport)
	binary.BigEndian.PutUint16(h[2:], dport)
	binary.BigEndian.PutUint16(h[4:], uint16(8+len(payload)))
	return append(h, payload...)
}

func tcp(sport, dport uint16, flags byte, payload []byte) []byte {
	h := make([]byte, 20)
	binary.BigEndian.PutUint16(h, sport)
	binary.BigEndian.PutUint16(h[2:], dport)
	h[12] = 5 << 4
	h[13] = flags
	return append(h, payload...)
}

// icmp6 builds an ICMPv6 message; NA/NS carry a target address.
func icmp6(typ uint8, target string) []byte {
	b := make([]byte, 8)
	b[0] = typ
	if target != "" {
		a := netip.MustParseAddr(target).As16()
		b = append(b, a[:]...)
	}
	return b
}

func checksum(b []byte) uint16 {
	var sum uint32
	for i := 0; i+1 < len(b); i += 2 {
		sum += uint32(binary.BigEndian.Uint16(b[i:]))
	}
	for sum > 0xffff {
		sum = sum&0xffff + sum>>16
	}
	return ^uint16(sum)
}

func TestFromContainer(t *testing.T) {
	d := newTestbed(t)
	flows := flowRecorder(t, d)
	mac := net.HardwareAddr{0x02, 0xa7, 10, 0, 0, 5}
	other := net.HardwareAddr{0x02, 0xa7, 10, 0, 0, 6}
	must(t, d.SetEndpoint(loopback, Endpoint{
		NamespaceID: 7,
		IPv4:        netip.MustParseAddr("10.0.0.5"),
		IPv6:        netip.MustParseAddr("fd00::5"),
		MAC:         mac,
	}))
	must(t, d.SetNamespace(7, Namespace{TxIfindex: 99, Zone: 17}))

	const ll = "fe80::a7:aff:fe00:5" // EUI-64 of mac
	arp := func(sha net.HardwareAddr, spa string) []byte {
		a := netip.MustParseAddr(spa).As4()
		b := []byte{0, 1, 8, 0, 6, 4, 0, 1}
		b = append(append(b, sha...), a[:]...)
		return append(b, make([]byte, 10)...)
	}
	// A destination options header in front of a router advertisement.
	dstOpts := append([]byte{58, 0, 1, 4, 0, 0, 0, 0}, icmp6(134, "")...)

	for _, tc := range []struct {
		name   string
		pkt    []byte
		action uint32
		reason Reason
	}{
		{"ipv4", ether(HostMAC, mac, unix.ETH_P_IP, ipv4("10.0.0.5", "10.0.1.1", unix.IPPROTO_UDP, udp(1000, 53, nil))), actOK, 0},
		{"ipv4 wrong source", ether(HostMAC, mac, unix.ETH_P_IP, ipv4("10.0.0.6", "10.0.1.1", unix.IPPROTO_UDP, udp(1000, 53, nil))), actShot, ReasonSpoof},
		{"wrong mac", ether(HostMAC, other, unix.ETH_P_IP, ipv4("10.0.0.5", "10.0.1.1", unix.IPPROTO_UDP, udp(1000, 53, nil))), actShot, ReasonSpoof},
		{"dhcp server", ether(HostMAC, mac, unix.ETH_P_IP, ipv4("10.0.0.5", "10.0.1.1", unix.IPPROTO_UDP, udp(67, 68, nil))), actShot, ReasonDHCP},
		{"ipv6", ether(HostMAC, mac, unix.ETH_P_IPV6, ipv6("fd00::5", "fd00::9", unix.IPPROTO_TCP, tcp(1000, 80, 0x02, nil))), actOK, 0},
		{"ipv6 wrong source", ether(HostMAC, mac, unix.ETH_P_IPV6, ipv6("fd00::6", "fd00::9", unix.IPPROTO_TCP, tcp(1000, 80, 0x02, nil))), actShot, ReasonSpoof},
		{"link-local neighbor solicitation", ether(HostMAC, mac, unix.ETH_P_IPV6, ipv6(ll, "ff02::1:ff00:1", unix.IPPROTO_ICMPV6, icmp6(135, "fe80::1"))), actOK, 0},
		{"link-local udp", ether(HostMAC, mac, unix.ETH_P_IPV6, ipv6(ll, "fe80::1", unix.IPPROTO_UDP, udp(1000, 53, nil))), actShot, ReasonSpoof},
		{"foreign link-local", ether(HostMAC, mac, unix.ETH_P_IPV6, ipv6("fe80::1234", "ff02::1", unix.IPPROTO_ICMPV6, icmp6(135, "fe80::1"))), actShot, ReasonSpoof},
		{"router advertisement", ether(HostMAC, mac, unix.ETH_P_IPV6, ipv6(ll, "ff02::1", unix.IPPROTO_ICMPV6, icmp6(134, ""))), actShot, ReasonNDP},
		{"hidden router advertisement", ether(HostMAC, mac, unix.ETH_P_IPV6, ipv6(ll, "ff02::1", unix.IPPROTO_DSTOPTS, dstOpts)), actShot, ReasonNDP},
		{"redirect", ether(HostMAC, mac, unix.ETH_P_IPV6, ipv6("fd00::5", "fd00::9", unix.IPPROTO_ICMPV6, icmp6(137, "fd00::7"))), actShot, ReasonNDP},
		{"foreign neighbor advertisement", ether(HostMAC, mac, unix.ETH_P_IPV6, ipv6("fd00::5", "fd00::9", unix.IPPROTO_ICMPV6, icmp6(136, "fd00::9"))), actShot, ReasonNDP},
		{"own neighbor advertisement", ether(HostMAC, mac, unix.ETH_P_IPV6, ipv6("fd00::5", "fd00::9", unix.IPPROTO_ICMPV6, icmp6(136, "fd00::5"))), actOK, 0},
		{"dhcpv6 server", ether(HostMAC, mac, unix.ETH_P_IPV6, ipv6("fd00::5", "fd00::9", unix.IPPROTO_UDP, udp(547, 546, nil))), actShot, ReasonDHCP},
		{"arp", ether(HostMAC, mac, unix.ETH_P_ARP, arp(mac, "10.0.0.5")), actOK, 0},
		{"arp wrong address", ether(HostMAC, mac, unix.ETH_P_ARP, arp(mac, "10.0.0.6")), actShot, ReasonSpoof},
		{"arp wrong mac", ether(HostMAC, mac, unix.ETH_P_ARP, arp(other, "10.0.0.5")), actShot, ReasonSpoof},
		{"unknown ethertype", ether(HostMAC, mac, 0x88cc, make([]byte, 46)), actShot, ReasonInvalid},
	} {
		d.run(t, tc.name, func(t *testing.T) {
			var out skBuff
			ret, err := d.container.FromContainer.Run(&ebpf.RunOptions{Data: tc.pkt, ContextOut: &out})
			must(t, err)
			if ret != tc.action {
				t.Fatalf("action %d, want %d", ret, tc.action)
			}
			switch {
			case ret == actShot:
				f := nextFlow(t, flows, FlowDrop)
				if f.Reason != tc.reason || f.NamespaceID != 7 {
					t.Fatalf("flow %+v, want drop %s", f, tc.reason)
				}
			case tc.pkt[12] != 0x08 || tc.pkt[13] != 0x06: // IP, not ARP
				if out.Mark != 17 {
					t.Fatalf("mark %d, want zone 17", out.Mark)
				}
			}
		})
	}
}

var (
	testMAC  = net.HardwareAddr{0x02, 0xa7, 10, 0, 0, 5}
	testUDP4 = ether(HostMAC, testMAC, unix.ETH_P_IP, ipv4("10.0.0.5", "10.0.1.1", unix.IPPROTO_UDP, udp(1000, 53, make([]byte, 958))))
)

func setTestEndpoint(t *testing.T, d *testbed, bandwidth uint64) {
	must(t, d.SetEndpoint(loopback, Endpoint{
		NamespaceID: 7,
		IPv4:        netip.MustParseAddr("10.0.0.5"),
		IPv6:        netip.MustParseAddr("fd00::5"),
		MAC:         testMAC,
		Bandwidth:   bandwidth,
	}))
}

func TestFromContainerLookups(t *testing.T) {
	d := newTestbed(t)
	flows := flowRecorder(t, d)
	run := func() uint32 {
		ret, err := d.container.FromContainer.Run(&ebpf.RunOptions{Data: testUDP4})
		must(t, err)
		return ret
	}

	if ret := run(); ret != actShot || nextFlow(t, flows, FlowDrop).Reason != ReasonNoEndpoint {
		t.Fatalf("without endpoint: action %d", ret)
	}
	setTestEndpoint(t, d, 0)
	if ret := run(); ret != actShot || nextFlow(t, flows, FlowDrop).Reason != ReasonNoNamespace {
		t.Fatalf("without namespace: action %d", ret)
	}
}

func TestBandwidth(t *testing.T) {
	d := newTestbed(t)
	flows := flowRecorder(t, d)
	setTestEndpoint(t, d, 1000) // the bucket floor of 128KB applies
	must(t, d.SetNamespace(7, Namespace{TxIfindex: 99, Zone: 17}))

	passed := 0
	for range 200 {
		ret, err := d.container.FromContainer.Run(&ebpf.RunOptions{Data: testUDP4})
		must(t, err)
		if ret == actOK {
			passed++
		}
	}
	// 1000-byte packets through a full 131072-byte bucket, plus at most a few
	// bytes of refill.
	if passed != 131 {
		t.Fatalf("%d packets passed, want 131", passed)
	}
	if f := nextFlow(t, flows, FlowDrop); f.Reason != ReasonBandwidth {
		t.Fatalf("drop reason %s", f.Reason)
	}
}

func TestFlowLifecycle(t *testing.T) {
	d := newTestbed(t)
	flows := flowRecorder(t, d)
	setTestEndpoint(t, d, 0)
	must(t, d.SetNamespace(7, Namespace{TxIfindex: 99, Zone: 17}))
	segment := func(flags byte) []byte {
		return ether(HostMAC, testMAC, unix.ETH_P_IP, ipv4("10.0.0.5", "10.0.1.1", unix.IPPROTO_TCP, tcp(4000, 443, flags, nil)))
	}

	for _, flags := range []byte{0x02, 0x10, 0x11, 0x10} { // SYN, ACK, FIN+ACK, trailing ACK
		_, err := d.container.FromContainer.Run(&ebpf.RunOptions{Data: segment(flags)})
		must(t, err)
	}
	start := nextFlow(t, flows, FlowStart)
	want := netip.MustParseAddrPort("10.0.0.5:4000")
	if start.Src != want || start.Dst != netip.MustParseAddrPort("10.0.1.1:443") || start.Proto != unix.IPPROTO_TCP {
		t.Fatalf("start %+v", start)
	}
	end := nextFlow(t, flows, FlowEnd)
	if end.Packets != 3 || end.Bytes != 3*54 || end.Start != start.Start || end.Src != want {
		t.Fatalf("end %+v", end)
	}
	select {
	case f := <-flows:
		t.Fatalf("record after end: %+v", f)
	case <-time.After(100 * time.Millisecond):
	}
}

// remoteTestbed has a backbone device with a WireGuard-style route to
// 100.64.0.2 and an underlay route to 100.64.0.3, and domain 5 on loopback.
func remoteTestbed(t *testing.T, d *testbed) {
	bb := addLink(t, &netlink.Dummy{LinkAttrs: netlink.LinkAttrs{Name: "bb0"}})
	must(t, netlink.AddrAdd(bb, &netlink.Addr{IPNet: prefix("192.168.1.1/24")}))
	addRoute(t, &netlink.Route{LinkIndex: bb.Attrs().Index, Dst: prefix("100.64.0.2/32")})
	addRoute(t, &netlink.Route{LinkIndex: bb.Attrs().Index, Dst: prefix("100.64.0.3/32"), Gw: net.ParseIP("192.168.1.3")})
	must(t, d.SetDomain(loopback, 5))
	must(t, d.SetNode(netip.MustParseAddr("100.64.0.2"), Node{Path: PathWireGuard}))
	must(t, d.SetNode(netip.MustParseAddr("100.64.0.3"), Node{Path: PathUnderlay}))
	must(t, d.SetNode(netip.MustParseAddr("100.64.0.4"), Node{Path: PathWireGuard})) // no kernel route
	for _, r := range []struct {
		prefix string
		node   string
	}{
		{"10.1.0.0/24", "100.64.0.2"},
		{"fd00:1::/64", "100.64.0.2"},
		{"10.1.1.0/24", "100.64.0.3"},
		{"10.1.2.0/24", "100.64.0.4"},
		{"10.1.3.0/24", "100.64.0.9"}, // unknown node
	} {
		must(t, d.SetRoute(5, netip.MustParsePrefix(r.prefix), Route{Node: netip.MustParseAddr(r.node), NamespaceID: 9}))
	}
}

func TestToRemote(t *testing.T) {
	d := newTestbed(t)
	flows := flowRecorder(t, d)
	remoteTestbed(t, d)

	for _, tc := range []struct {
		name   string
		inner  []byte
		v6     bool
		node   string
		action uint32
	}{
		{"wireguard", ipv4("10.0.0.5", "10.1.0.7", unix.IPPROTO_UDP, udp(1000, 53, []byte("hello"))), false, "100.64.0.2", actRedirect},
		{"ipv6 inner", ipv6("fd00::5", "fd00:1::7", unix.IPPROTO_UDP, udp(1000, 53, []byte("hello"))), true, "100.64.0.2", actRedirect},
		{"underlay", ipv4("10.0.0.5", "10.1.1.7", unix.IPPROTO_TCP, tcp(1000, 80, 0x02, nil)), false, "100.64.0.3", actRedirect},
		{"no kernel route", ipv4("10.0.0.5", "10.1.2.7", unix.IPPROTO_UDP, udp(1000, 53, nil)), false, "", actShot},
		{"unknown node", ipv4("10.0.0.5", "10.1.3.7", unix.IPPROTO_UDP, udp(1000, 53, nil)), false, "", actShot},
		{"no remote route", ipv4("10.0.0.5", "10.9.0.7", unix.IPPROTO_UDP, udp(1000, 53, nil)), false, "", actShot},
	} {
		d.run(t, tc.name, func(t *testing.T) {
			proto := uint16(unix.ETH_P_IP)
			if tc.v6 {
				proto = unix.ETH_P_IPV6
			}
			pkt := ether(HostMAC, HostMAC, proto, tc.inner)
			out := make([]byte, len(pkt)+36)
			ret, err := d.backbone.ToRemote.Run(&ebpf.RunOptions{Data: pkt, DataOut: out})
			must(t, err)
			if ret != tc.action {
				t.Fatalf("action %d, want %d", ret, tc.action)
			}
			if ret == actShot {
				if f := nextFlow(t, flows, FlowDrop); f.Reason != ReasonNoRoute {
					t.Fatalf("drop reason %s", f.Reason)
				}
				return
			}
			checkEncap(t, out, tc.inner, tc.node, tc.v6)
		})
	}
}

func checkEncap(t *testing.T, out, inner []byte, node string, v6 bool) {
	t.Helper()
	if binary.BigEndian.Uint16(out[12:]) != unix.ETH_P_IP {
		t.Fatalf("ethertype %#x", out[12:14])
	}
	ip, u, h := out[14:34], out[34:42], out[42:50]
	src, dst := netip.AddrFrom4([4]byte(ip[12:16])), netip.AddrFrom4([4]byte(ip[16:20]))
	switch {
	case ip[0] != 0x45 || ip[9] != unix.IPPROTO_UDP || ip[6] != 0x40:
		t.Fatalf("outer header %x", ip)
	case int(binary.BigEndian.Uint16(ip[2:])) != len(out)-14:
		t.Fatalf("total length %d", binary.BigEndian.Uint16(ip[2:]))
	case checksum(ip) != 0:
		t.Fatal("bad IPv4 checksum")
	case src != testBackbone || dst != netip.MustParseAddr(node):
		t.Fatalf("outer %s -> %s", src, dst)
	case binary.BigEndian.Uint16(u[2:]) != 7472 || binary.BigEndian.Uint16(u) < 0x8000:
		t.Fatalf("udp ports %x", u[:4])
	case int(binary.BigEndian.Uint16(u[4:])) != len(out)-34 || binary.BigEndian.Uint16(u[6:]) != 0:
		t.Fatalf("udp length/checksum %x", u[4:])
	case binary.BigEndian.Uint16(h) != 0xA7E1 || h[1+1] != 1 || (h[3] == 1) != v6 || binary.BigEndian.Uint32(h[4:]) != 9:
		t.Fatalf("atellar header %x", h)
	case string(out[50:]) != string(inner):
		t.Fatal("inner packet changed")
	}
}

// encap builds what to_remote sends: outer headers from src plus an inner packet.
func encap(src string, ns uint32, v6 bool, magic uint16, inner []byte) []byte {
	h := make([]byte, 8)
	binary.BigEndian.PutUint16(h, magic)
	h[2] = 1
	if v6 {
		h[3] = 1
	}
	binary.BigEndian.PutUint32(h[4:], ns)
	return ipv4(src, testBackbone.String(), unix.IPPROTO_UDP, udp(40000, 7472, append(h, inner...)))
}

func TestFromBackbone(t *testing.T) {
	d := newTestbed(t)
	flows := flowRecorder(t, d)

	// Private namespace 9: VRF with atl-tx and a container veth.
	vrf := addLink(t, &netlink.Vrf{LinkAttrs: netlink.LinkAttrs{Name: "vrf9"}, Table: 109})
	tx := addLink(t, &netlink.Dummy{LinkAttrs: netlink.LinkAttrs{Name: "atl-tx9", MasterIndex: vrf.Attrs().Index}})
	veth := addLink(t, &netlink.Veth{LinkAttrs: netlink.LinkAttrs{Name: "atl5", MasterIndex: vrf.Attrs().Index}, PeerName: "atl5p"})
	for _, dst := range []string{"10.2.0.5/32", "fd00:2::5/128"} {
		addRoute(t, &netlink.Route{LinkIndex: veth.Attrs().Index, Dst: prefix(dst), Table: 109})
	}
	must(t, d.SetNamespace(9, Namespace{TxIfindex: tx.Attrs().Index, Zone: 20}))
	must(t, d.SetNamespace(3, Namespace{TxIfindex: 77, Zone: 21, Stack: true})) // Default namespace
	const arrival = 42
	must(t, d.SetNode(netip.MustParseAddr("100.64.0.2"), Node{Path: PathUnderlay, Ifindex: arrival}))

	in4 := ipv4("10.3.0.1", "10.2.0.5", unix.IPPROTO_UDP, udp(1000, 53, []byte("hello")))
	in6 := ipv6("fd00:3::1", "fd00:2::5", unix.IPPROTO_UDP, udp(1000, 53, []byte("hello")))
	other := HostMAC

	for _, tc := range []struct {
		name    string
		outer   []byte
		ingress uint32
		action  uint32
		reason  Reason
		inner   []byte // expected packet after the Ethernet header
		mark    uint32
	}{
		{"private", encap("100.64.0.2", 9, false, 0xA7E1, in4), arrival, actRedirect, 0, in4, 0},
		{"private ipv6", encap("100.64.0.2", 9, true, 0xA7E1, in6), arrival, actRedirect, 0, in6, 0},
		{"default stack", encap("100.64.0.2", 3, false, 0xA7E1, in4), arrival, actRedirect, 0, in4, 21},
		{"default stack ipv6", encap("100.64.0.2", 3, true, 0xA7E1, in6), arrival, actRedirect, 0, in6, 21},
		{"wrong interface", encap("100.64.0.2", 9, false, 0xA7E1, in4), arrival + 1, actShot, ReasonSpoof, nil, 0},
		{"unknown source", encap("100.64.0.8", 9, false, 0xA7E1, in4), arrival, actShot, ReasonSpoof, nil, 0},
		{"bad magic", encap("100.64.0.2", 9, false, 0xBEEF, in4), arrival, actShot, ReasonInvalid, nil, 0},
		{"unknown namespace", encap("100.64.0.2", 4, false, 0xA7E1, in4), arrival, actShot, ReasonNoNamespace, nil, 0},
		{"no route in vrf", encap("100.64.0.2", 9, false, 0xA7E1, ipv4("10.3.0.1", "10.2.0.6", unix.IPPROTO_UDP, udp(1000, 53, nil))), arrival, actShot, ReasonNoRoute, nil, 0},
		{"not atellar", ipv4("100.64.0.8", testBackbone.String(), unix.IPPROTO_UDP, udp(1000, 51820, nil)), arrival, actOK, 0, nil, 0},
	} {
		d.run(t, tc.name, func(t *testing.T) {
			pkt := ether(other, other, unix.ETH_P_IP, tc.outer)
			out := make([]byte, len(pkt))
			ctx := skBuff{IngressIfindex: tc.ingress}
			var ctxOut skBuff
			opts := &ebpf.RunOptions{Data: pkt, DataOut: out, Context: &ctx, ContextOut: &ctxOut}
			ret, err := d.backbone.FromUnderlay.Run(opts)
			must(t, err)
			if ret != tc.action {
				t.Fatalf("action %d, want %d", ret, tc.action)
			}
			switch ret {
			case actShot:
				if f := nextFlow(t, flows, FlowDrop); f.Reason != tc.reason {
					t.Fatalf("drop reason %s, want %s", f.Reason, tc.reason)
				}
			case actRedirect:
				out = opts.DataOut
				proto := uint16(unix.ETH_P_IP)
				if tc.inner[0]>>4 == 6 {
					proto = unix.ETH_P_IPV6
				}
				if string(out[:6]) != string(HostMAC) || binary.BigEndian.Uint16(out[12:]) != proto {
					t.Fatalf("ethernet header %x", out[:14])
				}
				if string(out[14:]) != string(tc.inner) {
					t.Fatalf("decapsulated %x, want %x", out[14:], tc.inner)
				}
				if ctxOut.Mark != tc.mark {
					t.Fatalf("mark %d, want %d", ctxOut.Mark, tc.mark)
				}
			}
		})
	}
}

// TestGSO documents that BPF_PROG_TEST_RUN cannot build a real GSO packet:
// it sets gso_size but not gso_type, and bpf_skb_adjust_room refuses GSO
// packets that are neither TCP nor UDP_L4. Real GSO encapsulation is covered
// by the e2e suite.
func TestGSO(t *testing.T) {
	d := newTestbed(t)
	remoteTestbed(t, d)
	pkt := ether(HostMAC, HostMAC, unix.ETH_P_IP, ipv4("10.0.0.5", "10.1.0.7", unix.IPPROTO_TCP, tcp(1000, 80, 0x10, make([]byte, 2000))))
	ctx := skBuff{GsoSegs: 2, GsoSize: 1000}
	flows := flowRecorder(t, d)
	ret, err := d.backbone.ToRemote.Run(&ebpf.RunOptions{Data: pkt, Context: &ctx})
	must(t, err)
	if ret != actShot || nextFlow(t, flows, FlowDrop).Reason != ReasonInvalid {
		t.Fatalf("action %d: test-run GSO packets are encapsulated now, assert the result instead", ret)
	}
}

func TestSocketLB(t *testing.T) {
	d := newTestbed(t)
	const cgroup = "/sys/fs/cgroup" // the test's own cgroup inside its container
	var st unix.Stat_t
	must(t, unix.Stat(cgroup, &st))
	must(t, d.AttachCgroup(cgroup))
	must(t, d.SetCgroupDomain(st.Ino, 5))

	for _, tc := range []struct {
		network, listen, service string
		proto                    uint8
	}{
		{"tcp4", "127.0.0.1:0", "10.96.0.10:80", unix.IPPROTO_TCP},
		{"tcp6", "[::1]:0", "[fd00:96::10]:80", unix.IPPROTO_TCP},
		{"udp4", "127.0.0.1:0", "10.96.0.10:53", unix.IPPROTO_UDP},
		{"udp6", "[::1]:0", "[fd00:96::10]:53", unix.IPPROTO_UDP},
	} {
		d.run(t, tc.network, func(t *testing.T) {
			svc := Service{DomainID: 5, Proto: tc.proto, Addr: netip.MustParseAddrPort(tc.service)}
			var backend netip.AddrPort
			var exchange func() net.Addr
			if tc.proto == unix.IPPROTO_TCP {
				ln, err := net.Listen(tc.network, tc.listen)
				must(t, err)
				defer ln.Close()
				backend = ln.Addr().(*net.TCPAddr).AddrPort()
				exchange = func() net.Addr {
					c, err := net.DialTimeout(tc.network, tc.service, time.Second)
					must(t, err)
					defer c.Close()
					return c.RemoteAddr() // getpeername
				}
			} else {
				srv, err := net.ListenPacket(tc.network, tc.listen)
				must(t, err)
				defer srv.Close()
				backend = srv.LocalAddr().(*net.UDPAddr).AddrPort()
				exchange = func() net.Addr {
					c, err := net.ListenPacket(tc.network, tc.listen)
					must(t, err)
					defer c.Close()
					must(t, c.SetDeadline(time.Now().Add(time.Second)))
					must(t, srv.SetDeadline(time.Now().Add(time.Second)))
					_, err = c.WriteTo([]byte("ping"), net.UDPAddrFromAddrPort(svc.Addr)) // sendmsg
					must(t, err)
					buf := make([]byte, 8)
					_, from, err := srv.ReadFrom(buf)
					must(t, err)
					_, err = srv.WriteTo([]byte("pong"), from)
					must(t, err)
					_, from, err = c.ReadFrom(buf) // recvmsg
					must(t, err)
					return from
				}
			}
			// The remote backend is never chosen while a local one exists.
			remote := netip.AddrPortFrom(backend.Addr(), 1)
			must(t, d.SetService(svc, []netip.AddrPort{backend}, []netip.AddrPort{remote}))
			for range 5 {
				if got := exchange().String(); got != svc.Addr.String() {
					t.Fatalf("peer %s, want the service %s", got, svc.Addr)
				}
			}
		})
	}
}

func TestAttach(t *testing.T) {
	d := newTestbed(t)
	pinDir := filepath.Dir(d.links)
	veth := addLink(t, &netlink.Veth{LinkAttrs: netlink.LinkAttrs{Name: "atl7"}, PeerName: "atl7p"})
	idx := veth.Attrs().Index
	attached := func() int {
		ids, err := link.QueryPrograms(link.QueryOptions{Target: idx, Attach: ebpf.AttachTCXIngress})
		must(t, err)
		return len(ids.Programs)
	}

	must(t, d.AttachContainer(idx))
	must(t, d.AttachContainer(idx)) // updates the pinned link
	must(t, d.AttachBackbone(idx))  // swaps the program of the same hook
	if n := attached(); n != 1 {
		t.Fatalf("%d programs attached, want 1", n)
	}
	must(t, d.Detach(idx))
	if n := attached(); n != 0 {
		t.Fatalf("%d programs attached after detach", n)
	}

	// A deleted interface leaves a defunct pinned link that Open removes.
	must(t, d.AttachContainer(idx))
	must(t, netlink.LinkDel(veth))
	d2, err := Open(pinDir, testBackbone)
	must(t, err)
	defer d2.Close()
	if _, err := os.Stat(tcPin(d.links, idx, true)); !os.IsNotExist(err) {
		t.Fatalf("defunct link still pinned: %v", err)
	}
}

func TestClsact(t *testing.T) {
	d := newTestbed(t)
	dev := addLink(t, &netlink.Dummy{LinkAttrs: netlink.LinkAttrs{Name: "atl-tx1"}})
	filters := func() int {
		f, err := netlink.FilterList(dev, netlink.HANDLE_MIN_EGRESS)
		must(t, err)
		return len(f)
	}
	must(t, attachClsact(dev.Attrs().Index, d.backbone.ToRemote, false))
	must(t, attachClsact(dev.Attrs().Index, d.backbone.ToRemote, false)) // replaces
	if n := filters(); n != 1 {
		t.Fatalf("%d filters, want 1", n)
	}
	must(t, detachClsact(dev.Attrs().Index))
	if n := filters(); n != 0 {
		t.Fatalf("%d filters after detach", n)
	}
}

func TestReopen(t *testing.T) {
	d := newTestbed(t)
	pinDir := filepath.Dir(d.links)
	old := filepath.Join(pinDir, "maps-v0")
	must(t, os.Mkdir(old, 0o700))
	ep := Endpoint{
		NamespaceID: 7,
		IPv4:        netip.MustParseAddr("10.0.0.5"),
		IPv6:        netip.MustParseAddr("fd00::5"),
		MAC:         testMAC,
		Bandwidth:   1 << 20,
	}
	must(t, d.SetEndpoint(12, ep))

	d2, err := Open(pinDir, testBackbone)
	must(t, err)
	defer d2.Close()
	if _, err := os.Stat(old); !os.IsNotExist(err) {
		t.Fatalf("old maps kept: %v", err)
	}

	eps, err := OpenEndpoints(pinDir)
	must(t, err)
	defer eps.Close()
	got, ok, err := eps.Lookup(12)
	must(t, err)
	if !ok || got.NamespaceID != ep.NamespaceID || got.IPv4 != ep.IPv4 || got.IPv6 != ep.IPv6 ||
		got.MAC.String() != ep.MAC.String() || got.Bandwidth != ep.Bandwidth {
		t.Fatalf("endpoint %+v, want %+v", got, ep)
	}
	if _, ok, err := eps.Lookup(13); ok || err != nil {
		t.Fatalf("missing endpoint: ok %v, err %v", ok, err)
	}
	if err := eps.m.Put(uint32(13), &containerEndpoint{}); err == nil {
		t.Fatal("endpoints map is writable")
	}
}
