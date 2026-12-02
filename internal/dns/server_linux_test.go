package dns

import (
	"io"
	"log/slog"
	"net"
	"net/netip"
	"os"
	"runtime"
	"testing"
	"time"

	"github.com/miekg/dns"
	"github.com/vishvananda/netlink"
	"golang.org/x/sys/unix"

	"github.com/hasirciogluhq/atellar/internal/network/datapath"
)

// TestVRF runs the server in a private network namespace laid out like a
// node: a Default domain VRF with containers of namespaces a and b, and one
// VRF each for Private namespaces p1 and p2, whose containers have the same
// addresses. Containers live in their own network namespaces behind veths
// and query the server like real ones. Needs root.
func TestVRF(t *testing.T) {
	if os.Geteuid() != 0 {
		t.Skip("needs root")
	}
	// The test's thread moves to a fresh namespace (the node) and stays
	// locked to it; it ends with the test.
	runtime.LockOSThread()
	must(t, unix.Unshare(unix.CLONE_NEWNET))
	lo, err := netlink.LinkByIndex(1)
	must(t, err)
	must(t, netlink.LinkSetUp(lo))
	for _, p := range []string{"udp_l3mdev_accept", "tcp_l3mdev_accept"} {
		must(t, os.WriteFile("/proc/sys/net/ipv4/"+p, []byte("1"), 0))
	}
	dir := t.TempDir()
	must(t, unix.Mount("bpf", dir, "bpf", 0, ""))
	t.Cleanup(func() { unix.Unmount(dir, unix.MNT_DETACH) })
	d, err := datapath.Open(dir, netip.MustParseAddr("100.64.0.1"))
	must(t, err)
	t.Cleanup(func() { d.Close() })

	type container struct {
		name     string
		vrf      int // index into vrfs
		ns       uint32
		ip4, ip6 string
		netns    int
	}
	vrfs := []string{"vrf-default", "vrf-p1", "vrf-p2"}
	containers := []*container{
		{name: "a", vrf: 0, ns: nsA, ip4: "10.0.0.2", ip6: "fd00:10::2"},
		{name: "b", vrf: 0, ns: nsB, ip4: "10.0.0.3", ip6: "fd00:10::3"},
		{name: "p1", vrf: 1, ns: nsP1, ip4: "10.1.0.2", ip6: "fd00:20::2"},
		{name: "p2", vrf: 2, ns: nsP2, ip4: "10.1.0.2", ip6: "fd00:20::2"},
		{name: "unknown", vrf: 0, ip4: "10.0.0.4", ip6: "fd00:10::4"}, // not in endpoints_local
	}
	var vrfIndex []int
	for i, name := range vrfs {
		vrf := &netlink.Vrf{LinkAttrs: netlink.LinkAttrs{Name: name}, Table: uint32(100 + i)}
		must(t, netlink.LinkAdd(vrf))
		must(t, netlink.LinkSetUp(vrf))
		for _, a := range []netip.Addr{addr4, addr6} {
			must(t, netlink.AddrAdd(vrf, &netlink.Addr{IPNet: prefix(a), Flags: unix.IFA_F_NODAD}))
		}
		vrfIndex = append(vrfIndex, vrf.Index)
	}
	for _, c := range containers {
		c.netns = newNetns(t)
		ip4, ip6 := netip.MustParseAddr(c.ip4), netip.MustParseAddr(c.ip6)
		mac := net.HardwareAddr(append([]byte{0x02, 0xa7}, ip4.AsSlice()...))
		veth := &netlink.Veth{
			LinkAttrs: netlink.LinkAttrs{Name: "atl" + c.name, HardwareAddr: datapath.HostMAC, MasterIndex: vrfIndex[c.vrf]},
			PeerName:  "eth-" + c.name, PeerHardwareAddr: mac, PeerNamespace: netlink.NsFd(c.netns),
		}
		must(t, netlink.LinkAdd(veth))
		host, err := netlink.LinkByName(veth.Name)
		must(t, err)
		must(t, netlink.LinkSetUp(host))
		for _, a := range []netip.Addr{ip4, ip6} {
			must(t, netlink.RouteAdd(&netlink.Route{LinkIndex: host.Attrs().Index, Dst: prefix(a), Table: 100 + c.vrf}))
			must(t, netlink.NeighAdd(&netlink.Neigh{LinkIndex: host.Attrs().Index, Family: family(a), State: netlink.NUD_PERMANENT, IP: a.AsSlice(), HardwareAddr: mac}))
		}
		if c.ns != 0 {
			must(t, d.SetEndpoint(host.Attrs().Index, datapath.Endpoint{NamespaceID: c.ns, IPv4: ip4, IPv6: ip6, MAC: mac}))
		}
		inNetns(t, c.netns, func() {
			lo, err := netlink.LinkByIndex(1)
			must(t, err)
			must(t, netlink.LinkSetUp(lo))
			eth, err := netlink.LinkByName(veth.PeerName)
			must(t, err)
			for _, a := range []netip.Addr{ip4, ip6} {
				must(t, netlink.AddrAdd(eth, &netlink.Addr{IPNet: prefix(a), Flags: unix.IFA_F_NODAD}))
			}
			must(t, netlink.LinkSetUp(eth))
			for _, gw := range []netip.Addr{netip.MustParseAddr("169.254.1.1"), netip.MustParseAddr("fe80::1")} {
				must(t, netlink.NeighAdd(&netlink.Neigh{LinkIndex: eth.Attrs().Index, Family: family(gw), State: netlink.NUD_PERMANENT, IP: gw.AsSlice(), HardwareAddr: datapath.HostMAC}))
				must(t, netlink.RouteAdd(&netlink.Route{LinkIndex: eth.Attrs().Index, Gw: gw.AsSlice(), Flags: int(netlink.FLAG_ONLINK)}))
			}
		})
	}

	eps, err := datapath.OpenEndpoints(dir)
	must(t, err)
	t.Cleanup(func() { eps.Close() })
	s := &server{domain: "atellar.internal.", endpoints: eps, log: slog.New(slog.NewTextHandler(io.Discard, nil))}
	s.records.Store(index(testItems()))
	socks, err := s.listen(t.Context())
	must(t, err)
	done := make(chan struct{})
	go func() {
		s.serve(t.Context(), socks)
		close(done)
	}()
	t.Cleanup(func() { <-done })

	tests := []struct {
		from  string
		name  string
		qtype uint16
		rcode int
		want  string
	}{
		{"a", "web.atellar.internal.", dns.TypeA, dns.RcodeSuccess, "192.0.2.10"},
		{"a", "web.atellar.internal.", dns.TypeAAAA, dns.RcodeSuccess, "2001:db8::10"},
		{"b", "web.atellar.internal.", dns.TypeA, dns.RcodeSuccess, "192.0.2.11"},
		{"p1", "web.atellar.internal.", dns.TypeA, dns.RcodeSuccess, "192.0.2.20"},
		{"p2", "web.atellar.internal.", dns.TypeA, dns.RcodeSuccess, "192.0.2.21"},
		{"p2", "web.atellar.internal.", dns.TypeAAAA, dns.RcodeSuccess, "2001:db8::21"},
		{"a", "web.b.atellar.internal.", dns.TypeA, dns.RcodeSuccess, "192.0.2.11"},
		{"p1", "web.a.atellar.internal.", dns.TypeA, dns.RcodeNameError, ""},
		{"unknown", "web.atellar.internal.", dns.TypeA, dns.RcodeRefused, ""},
	}
	servers := []string{"169.254.1.53:53", "[fd00:a7e1::53]:53"}
	for _, c := range containers {
		inNetns(t, c.netns, func() {
			for _, tt := range tests {
				if tt.from != c.name {
					continue
				}
				for _, network := range []string{"udp", "tcp"} {
					for _, srv := range servers {
						client := &dns.Client{Net: network, Timeout: time.Second}
						resp, _, err := client.Exchange(new(dns.Msg).SetQuestion(tt.name, tt.qtype), srv)
						if err != nil {
							t.Errorf("%s %s %s %s: %v", c.name, network, srv, tt.name, err)
							continue
						}
						got := ""
						if len(resp.Answer) == 1 {
							switch rr := resp.Answer[0].(type) {
							case *dns.A:
								got = rr.A.String()
							case *dns.AAAA:
								got = rr.AAAA.String()
							}
						}
						if resp.Rcode != tt.rcode || got != tt.want || len(resp.Answer) > 1 {
							t.Errorf("%s %s %s %s %s: got %s %v, want %s %s", c.name, network, srv, tt.name, dns.TypeToString[tt.qtype],
								dns.RcodeToString[resp.Rcode], resp.Answer, dns.RcodeToString[tt.rcode], tt.want)
						}
					}
				}
			}
		})
	}
}

func must(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

func prefix(a netip.Addr) *net.IPNet {
	return &net.IPNet{IP: a.AsSlice(), Mask: net.CIDRMask(a.BitLen(), a.BitLen())}
}

func family(a netip.Addr) int {
	if a.Is4() {
		return unix.AF_INET
	}
	return unix.AF_INET6
}

// newNetns returns a new network namespace, kept alive by the returned fd.
func newNetns(t *testing.T) int {
	t.Helper()
	var fd int
	inThread(t, func() {
		must(t, unix.Unshare(unix.CLONE_NEWNET))
		var err error
		fd, err = unix.Open("/proc/thread-self/ns/net", unix.O_RDONLY|unix.O_CLOEXEC, 0)
		must(t, err)
	})
	t.Cleanup(func() { unix.Close(fd) })
	return fd
}

// inNetns runs f in the network namespace fd.
func inNetns(t *testing.T, fd int, f func()) {
	t.Helper()
	inThread(t, func() {
		must(t, unix.Setns(fd, unix.CLONE_NEWNET))
		f()
	})
}

// inThread runs f on a thread of its own, which exits afterwards, so no
// other goroutine runs in a namespace f moved it to. A failure in f fails
// the test.
func inThread(t *testing.T, f func()) {
	t.Helper()
	done := make(chan struct{})
	go func() {
		defer close(done)
		runtime.LockOSThread()
		f()
	}()
	<-done
	if t.Failed() {
		t.FailNow()
	}
}
