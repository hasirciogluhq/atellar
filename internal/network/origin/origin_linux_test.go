package origin

import (
	"context"
	"net"
	"net/netip"
	"os"
	"runtime"
	"testing"

	"github.com/hasirciogluhq/atellar/internal/pki/pkitest"
	"github.com/vishvananda/netlink"
	"golang.org/x/sys/unix"
)

// TestVRFBinding puts the same backend address in two network namespaces,
// one behind a veth enslaved to a VRF and one behind a veth in the main
// table. The Server must reach the first with the VRF's Route and the second
// without one. It adds links to the test process's network namespace (run
// it in a privileged container) and needs root.
func TestVRFBinding(t *testing.T) {
	if os.Geteuid() != 0 {
		t.Skip("needs root")
	}
	vrf := &netlink.Vrf{LinkAttrs: netlink.LinkAttrs{Name: "otest-dom"}, Table: 1473}
	addLink(t, vrf)
	backend := netip.MustParseAddrPort("10.147.0.2:8080")
	cases := []struct {
		name  string
		route Route
	}{
		{"vrf", Route{VRF: vrf.Name, Zone: 7}},
		{"main", Route{}},
	}
	for _, tc := range cases {
		host := "otest-" + tc.name
		addLink(t, &netlink.Veth{LinkAttrs: netlink.LinkAttrs{Name: host}, PeerName: host + "-c"})
		l, err := netlink.LinkByName(host)
		must(t, err)
		if tc.route.VRF != "" {
			must(t, netlink.LinkSetMaster(l, vrf))
		}
		// After enslaving, so the connected route lands in the VRF's table.
		a, err := netlink.ParseAddr("10.147.0.1/24")
		must(t, err)
		must(t, netlink.AddrAdd(l, a))
		ln, err := backendNetns(host+"-c", backend)
		must(t, err)
		serveBackend(t, ln, tc.name+": ")
	}

	p := pkitest.New(t)
	target := Target{NamespaceID: 1, IP: backend.Addr(), Port: backend.Port()}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			srv := startServer(t, p, p.KeyPair(t, nodeID), func(Target) (Route, bool) { return tc.route, true })
			c, err := newDialer(t, p, ingressID, srv).Dial(context.Background(), loopback, target)
			must(t, err)
			defer c.Close()
			if reply, err := exchange(c, "hi"); err != nil || reply != tc.name+": hi" {
				t.Fatalf("reply %q, %v", reply, err)
			}
		})
	}
}

func addLink(t *testing.T, l netlink.Link) {
	t.Helper()
	must(t, netlink.LinkAdd(l))
	t.Cleanup(func() { netlink.LinkDel(l) })
	must(t, netlink.LinkSetUp(l))
}

// backendNetns moves the link peer into a new network namespace, gives it
// addr's address and listens on addr there. The namespace lives as long as
// the listener.
func backendNetns(peer string, addr netip.AddrPort) (net.Listener, error) {
	type result struct {
		ln  net.Listener
		err error
	}
	ch := make(chan result)
	go func() {
		// The thread stays locked, so it exits with the goroutine instead of
		// going back to the pool in the new namespace.
		runtime.LockOSThread()
		ln, err := func() (net.Listener, error) {
			// A handle keeps its sockets in the namespace it was opened in,
			// where peer is; package-level calls use the thread's namespace.
			h, err := netlink.NewHandle()
			if err != nil {
				return nil, err
			}
			defer h.Close()
			l, err := h.LinkByName(peer)
			if err != nil {
				return nil, err
			}
			if err := unix.Unshare(unix.CLONE_NEWNET); err != nil {
				return nil, err
			}
			ns, err := unix.Open("/proc/thread-self/ns/net", unix.O_RDONLY|unix.O_CLOEXEC, 0)
			if err != nil {
				return nil, err
			}
			defer unix.Close(ns)
			if err := h.LinkSetNsFd(l, ns); err != nil {
				return nil, err
			}
			lo, err := netlink.LinkByName("lo")
			if err != nil {
				return nil, err
			}
			if l, err = netlink.LinkByName(peer); err != nil {
				return nil, err
			}
			for _, err := range []error{
				netlink.LinkSetUp(lo),
				netlink.AddrAdd(l, &netlink.Addr{IPNet: &net.IPNet{IP: addr.Addr().AsSlice(), Mask: net.CIDRMask(24, 32)}}),
				netlink.LinkSetUp(l),
			} {
				if err != nil {
					return nil, err
				}
			}
			return net.Listen("tcp4", addr.String())
		}()
		ch <- result{ln, err}
	}()
	r := <-ch
	return r.ln, r.err
}

func must(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}
