package origin

import (
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/netip"
	"sync"
	"sync/atomic"
	"testing"

	"github.com/hasirciogluhq/atellar/internal/pki"
	"github.com/hasirciogluhq/atellar/internal/pki/pkitest"
)

var (
	nodeID    = pki.Identity{Kind: pki.KindNode, Cluster: "c1", Name: "n1", SANs: []string{"127.0.0.1"}}
	ingressID = pki.Identity{Kind: pki.KindWorkload, Cluster: "c2", Name: "ingress"}
	loopback  = netip.MustParseAddr("127.0.0.1")
)

// trackingListener remembers accepted connections: one per TLS handshake.
type trackingListener struct {
	net.Listener
	mu    sync.Mutex
	conns []net.Conn
}

func (l *trackingListener) Accept() (net.Conn, error) {
	c, err := l.Listener.Accept()
	if err == nil {
		l.mu.Lock()
		l.conns = append(l.conns, c)
		l.mu.Unlock()
	}
	return c, err
}

func (l *trackingListener) accepted() int {
	l.mu.Lock()
	defer l.mu.Unlock()
	return len(l.conns)
}

func (l *trackingListener) closeConns() {
	l.mu.Lock()
	defer l.mu.Unlock()
	for _, c := range l.conns {
		c.Close()
	}
}

// startServer runs a Server with kp on loopback. lookup nil admits every
// target without a VRF.
func startServer(t *testing.T, p *pkitest.PKI, kp *pki.KeyPair, lookup func(Target) (Route, bool)) *trackingListener {
	t.Helper()
	if lookup == nil {
		lookup = func(Target) (Route, bool) { return Route{}, true }
	}
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	tl := &trackingListener{Listener: ln}
	s := &Server{KeyPair: kp, CAPEM: p.CA.PEM, Lookup: lookup, Log: slog.New(slog.DiscardHandler)}
	go s.Serve(tl)
	t.Cleanup(func() { ln.Close(); tl.closeConns() })
	return tl
}

// newDialer returns a Dialer whose connections to any node reach srv, since
// the tests cannot listen on Port.
func newDialer(t *testing.T, p *pkitest.PKI, id pki.Identity, srv net.Listener) *Dialer {
	t.Helper()
	d, err := NewDialer(p.KeyPair(t, id), p.CA.PEM)
	if err != nil {
		t.Fatal(err)
	}
	d.rt.DialContext = func(ctx context.Context, network, _ string) (net.Conn, error) {
		return (&net.Dialer{}).DialContext(ctx, network, srv.Addr().String())
	}
	t.Cleanup(d.rt.CloseIdleConnections)
	return d
}

// startBackend listens on addr and serves it like serveBackend.
func startBackend(t *testing.T, network, addr, prefix string) netip.AddrPort {
	t.Helper()
	ln, err := net.Listen(network, addr)
	if err != nil {
		t.Skipf("listen %s: %v", addr, err)
	}
	return serveBackend(t, ln, prefix)
}

// serveBackend reads each connection to EOF, replies prefix and the data,
// and closes it.
func serveBackend(t *testing.T, ln net.Listener, prefix string) netip.AddrPort {
	t.Cleanup(func() { ln.Close() })
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			go func() {
				defer c.Close()
				data, err := io.ReadAll(c)
				if err == nil {
					fmt.Fprintf(c, "%s%s", prefix, data)
				}
			}()
		}
	}()
	return ln.Addr().(*net.TCPAddr).AddrPort()
}

// exchange sends msg, half-closes and returns the reply.
func exchange(c net.Conn, msg string) (string, error) {
	if _, err := io.WriteString(c, msg); err != nil {
		return "", err
	}
	if err := c.(interface{ CloseWrite() error }).CloseWrite(); err != nil {
		return "", err
	}
	reply, err := io.ReadAll(c)
	return string(reply), err
}

func TestTunnel(t *testing.T) {
	for _, tc := range []struct {
		name, network, addr string
		ns                  uint32
	}{
		{"ipv4", "tcp4", "127.0.0.1:0", 7},
		{"ipv6", "tcp6", "[::1]:0", 1<<32 - 1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			p := pkitest.New(t)
			backend := startBackend(t, tc.network, tc.addr, "got: ")
			want := Target{NamespaceID: tc.ns, IP: backend.Addr(), Port: backend.Port()}
			got := make(chan Target, 1)
			srv := startServer(t, p, p.KeyPair(t, nodeID), func(t Target) (Route, bool) {
				got <- t
				return Route{}, true
			})
			d := newDialer(t, p, ingressID, srv)

			ctx, cancel := context.WithCancel(context.Background())
			c, err := d.Dial(ctx, loopback, want)
			// The stream outlives the dial context.
			cancel()
			if err != nil {
				t.Fatal(err)
			}
			defer c.Close()
			if seen := <-got; seen != want {
				t.Fatalf("server saw target %+v, want %+v", seen, want)
			}
			reply, err := exchange(c, "hello")
			if err != nil || reply != "got: hello" {
				t.Fatalf("reply %q, %v", reply, err)
			}
		})
	}
}

func TestDialErrors(t *testing.T) {
	ln, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	closed := ln.Addr().(*net.TCPAddr).AddrPort()
	ln.Close()
	for _, tc := range []struct {
		name  string
		local bool
		want  error
	}{
		{"not on node", false, ErrNotLocal},
		{"container down", true, ErrUnreachable},
	} {
		t.Run(tc.name, func(t *testing.T) {
			p := pkitest.New(t)
			srv := startServer(t, p, p.KeyPair(t, nodeID), func(Target) (Route, bool) { return Route{}, tc.local })
			d := newDialer(t, p, ingressID, srv)
			_, err := d.Dial(context.Background(), loopback, Target{NamespaceID: 1, IP: closed.Addr(), Port: closed.Port()})
			if !errors.Is(err, tc.want) {
				t.Fatalf("got %v, want %v", err, tc.want)
			}
		})
	}
}

func TestIdentities(t *testing.T) {
	for _, tc := range []struct {
		name     string
		client   pki.Identity
		node     pki.Identity
		wantOpen bool
	}{
		{"ingress", ingressID, nodeID, true},
		{"node client", nodeID, nodeID, false},
		{"dns workload", pki.Identity{Kind: pki.KindWorkload, Cluster: "c2", Name: "dns"}, nodeID, false},
		{"node cert for another IP", ingressID, pki.Identity{Kind: pki.KindNode, Cluster: "c1", Name: "n2", SANs: []string{"10.0.0.2"}}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			p := pkitest.New(t)
			backend := startBackend(t, "tcp4", "127.0.0.1:0", "got: ")
			var looked atomic.Bool
			srv := startServer(t, p, p.KeyPair(t, tc.node), func(Target) (Route, bool) {
				looked.Store(true)
				return Route{}, true
			})
			d := newDialer(t, p, tc.client, srv)
			c, err := d.Dial(context.Background(), loopback, Target{NamespaceID: 1, IP: backend.Addr(), Port: backend.Port()})
			if tc.wantOpen != (err == nil) || tc.wantOpen != looked.Load() {
				t.Fatalf("open %v, lookup %v, err %v", err == nil, looked.Load(), err)
			}
			if err == nil {
				c.Close()
			}
		})
	}
}

func TestStreamsShareConnection(t *testing.T) {
	p := pkitest.New(t)
	backend := startBackend(t, "tcp4", "127.0.0.1:0", "got: ")
	srv := startServer(t, p, p.KeyPair(t, nodeID), nil)
	d := newDialer(t, p, ingressID, srv)
	target := Target{NamespaceID: 1, IP: backend.Addr(), Port: backend.Port()}

	// Open the connection first so the concurrent dials find it.
	c, err := d.Dial(context.Background(), loopback, target)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	var wg sync.WaitGroup
	errs := make(chan error, 50)
	for i := range cap(errs) {
		wg.Go(func() {
			c, err := d.Dial(context.Background(), loopback, target)
			if err != nil {
				errs <- err
				return
			}
			defer c.Close()
			msg := fmt.Sprint(i)
			if reply, err := exchange(c, msg); err != nil || reply != "got: "+msg {
				errs <- fmt.Errorf("stream %d: reply %q, %v", i, reply, err)
			}
		})
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		t.Error(err)
	}
	if n := srv.accepted(); n != 1 {
		t.Fatalf("%d connections, want 1", n)
	}
}

func TestRedial(t *testing.T) {
	p := pkitest.New(t)
	backend := startBackend(t, "tcp4", "127.0.0.1:0", "got: ")
	srv := startServer(t, p, p.KeyPair(t, nodeID), nil)
	d := newDialer(t, p, ingressID, srv)
	target := Target{NamespaceID: 1, IP: backend.Addr(), Port: backend.Port()}

	c, err := d.Dial(context.Background(), loopback, target)
	if err != nil {
		t.Fatal(err)
	}
	srv.closeConns()
	if _, err := io.ReadAll(c); err == nil {
		t.Fatal("stream survived its connection")
	}
	c.Close()

	c, err = d.Dial(context.Background(), loopback, target)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	if reply, err := exchange(c, "again"); err != nil || reply != "got: again" {
		t.Fatalf("reply %q, %v", reply, err)
	}
	if n := srv.accepted(); n != 2 {
		t.Fatalf("%d connections, want 2", n)
	}
}
