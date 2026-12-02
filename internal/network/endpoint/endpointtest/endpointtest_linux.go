// Package endpointtest holds fixtures for tests that build routing domains and
// containers in private network namespaces. They need root.
package endpointtest

import (
	"fmt"
	"net"
	"net/netip"
	"os"
	"runtime"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/vishvananda/netlink"
	"golang.org/x/sys/unix"

	"github.com/hasirciogluhq/atellar/internal/network/endpoint"
)

const timeout = 500 * time.Millisecond

// Node moves the calling test into a fresh network namespace, the test
// node's host namespace, and returns its path. The test goroutine stays
// locked to its thread, which ends with the test.
func Node(t *testing.T) string {
	t.Helper()
	if os.Geteuid() != 0 {
		t.Skip("needs root")
	}
	runtime.LockOSThread()
	if err := unix.Unshare(unix.CLONE_NEWNET); err != nil {
		t.Fatal(err)
	}
	lo, err := netlink.LinkByName("lo")
	if err == nil {
		err = netlink.LinkSetUp(lo)
	}
	if err != nil {
		t.Fatal(err)
	}
	return fmt.Sprintf("/proc/%d/task/%d/ns/net", os.Getpid(), unix.Gettid())
}

// Do runs fn in the network namespace at ns on a thread discarded afterwards.
func Do(ns string, fn func() error) error {
	errc := make(chan error, 1)
	go func() {
		runtime.LockOSThread()
		fd, err := unix.Open(ns, unix.O_RDONLY|unix.O_CLOEXEC, 0)
		if err != nil {
			errc <- err
			return
		}
		defer unix.Close(fd)
		if err := unix.Setns(fd, unix.CLONE_NEWNET); err != nil {
			errc <- err
			return
		}
		errc <- fn()
	}()
	return <-errc
}

// NetNS creates a named network namespace removed at cleanup.
func NetNS(t *testing.T, name string) string {
	t.Helper()
	name = strings.NewReplacer("/", "-").Replace(t.Name()) + "-" + name
	ns, err := endpoint.NewNetNS(name)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { endpoint.DeleteNetNS(name) })
	return ns
}

// Container creates a container with host veth hostName in an existing
// domain and returns its namespace and host ifindex.
func Container(t *testing.T, hostName string, domain uint32, ipv4, ipv6 string) (string, int) {
	t.Helper()
	ns := NetNS(t, hostName)
	idx, err := endpoint.AddContainer(endpoint.Container{HostName: hostName, NetNS: ns, Domain: domain,
		IPv4: netip.MustParseAddr(ipv4), IPv6: netip.MustParseAddr(ipv6)})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { endpoint.RemoveContainer(hostName) })
	return ns, idx
}

// Echo answers UDP datagrams to addr (host:port, host optional) in ns with
// "<name> <source>".
func Echo(t *testing.T, ns, name, addr string) {
	t.Helper()
	var c net.PacketConn
	err := Do(ns, func() (err error) {
		c, err = net.ListenPacket("udp", addr)
		return err
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { c.Close() })
	go func() {
		buf := make([]byte, 64)
		for {
			_, from, err := c.ReadFrom(buf)
			if err != nil {
				return
			}
			c.WriteTo([]byte(name+" "+from.String()), from)
		}
	}()
}

// Ask sends a datagram from ns, from local port lport (0: any), to addr and
// returns the answer and where it came from; ok is false without an answer.
func Ask(t *testing.T, ns string, lport int, addr string) (answer string, from string, ok bool) {
	t.Helper()
	var c net.PacketConn
	err := Do(ns, func() (err error) {
		c, err = net.ListenPacket("udp", fmt.Sprintf(":%d", lport))
		return err
	})
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	to, err := net.ResolveUDPAddr("udp", addr)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := c.WriteTo([]byte("?"), to); err != nil {
		return "", "", false
	}
	c.SetReadDeadline(time.Now().Add(timeout))
	buf := make([]byte, 64)
	n, src, err := c.ReadFrom(buf)
	if err != nil {
		return "", "", false
	}
	return string(buf[:n]), netip.MustParseAddrPort(src.String()).String(), true
}

// AskVRF sends a datagram from a host socket bound to a VRF device to addr
// and returns the answer, empty without one.
func AskVRF(t *testing.T, vrf, addr string) string {
	t.Helper()
	lc := net.ListenConfig{Control: func(_, _ string, c syscall.RawConn) error {
		var err error
		if cerr := c.Control(func(fd uintptr) { err = unix.BindToDevice(int(fd), vrf) }); cerr != nil {
			return cerr
		}
		return err
	}}
	c, err := lc.ListenPacket(t.Context(), "udp", ":0")
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	to, err := net.ResolveUDPAddr("udp", addr)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := c.WriteTo([]byte("?"), to); err != nil {
		return ""
	}
	c.SetReadDeadline(time.Now().Add(timeout))
	buf := make([]byte, 64)
	n, _, err := c.ReadFrom(buf)
	if err != nil {
		return ""
	}
	return string(buf[:n])
}

// ServeTCP accepts TCP connections to port in ns and writes "hi" on each.
func ServeTCP(t *testing.T, ns string, port int) {
	t.Helper()
	var l net.Listener
	err := Do(ns, func() (err error) {
		l, err = net.Listen("tcp", fmt.Sprintf(":%d", port))
		return err
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { l.Close() })
	go func() {
		for {
			c, err := l.Accept()
			if err != nil {
				return
			}
			c.Write([]byte("hi"))
			c.Close()
		}
	}()
}

// DialTCP reports whether a TCP connection from ns to addr gets "hi".
func DialTCP(t *testing.T, ns, addr string) bool {
	t.Helper()
	var c net.Conn
	Do(ns, func() (err error) {
		c, err = net.DialTimeout("tcp", addr, timeout)
		return err
	})
	if c == nil {
		return false
	}
	defer c.Close()
	c.SetReadDeadline(time.Now().Add(timeout))
	buf := make([]byte, 2)
	n, _ := c.Read(buf)
	return string(buf[:n]) == "hi"
}
