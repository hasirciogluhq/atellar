package ingress

import (
	"bufio"
	"context"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/asn1"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"os"
	"slices"
	"strconv"
	"sync"
	"testing"
	"time"

	"connectrpc.com/connect"
	"golang.org/x/crypto/acme"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/api/atellar/v1/atellarv1connect"
	"github.com/hasirciogluhq/atellar/internal/network/origin"
	"github.com/hasirciogluhq/atellar/internal/pki"
	"github.com/hasirciogluhq/atellar/internal/pki/pkitest"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

// fakeManager serves the workload stream like a Manager: a feed the test
// fills, tunnel certificates from the test CA, every lease granted, and
// challenges and certificates put straight back into the feed.
type fakeManager struct {
	atellarv1connect.UnimplementedManagerServiceHandler
	ca   *pki.CA
	feed *stream.Feed

	mu      sync.Mutex
	puts    []string // challenge tokens, in order
	deletes []string
}

func (f *fakeManager) Subscribe(ctx context.Context, bidi *connect.BidiStream[v1.WorkloadMessage, v1.WorkloadUpdate]) error {
	if _, err := bidi.Receive(); err != nil {
		return err
	}
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()
	var sendMu sync.Mutex
	send := func(u *v1.WorkloadUpdate) error {
		sendMu.Lock()
		defer sendMu.Unlock()
		return bidi.Send(u)
	}
	go f.feed.Serve(ctx, func(c *v1.Changes) error {
		return send(&v1.WorkloadUpdate{Msg: &v1.WorkloadUpdate_Changes{Changes: c}})
	})
	for {
		msg, err := bidi.Receive()
		if err != nil {
			return nil
		}
		switch m := msg.Msg.(type) {
		case *v1.WorkloadMessage_CsrPem:
			pub, err := pki.ParseCSR([]byte(m.CsrPem))
			if err != nil {
				return err
			}
			cert, err := f.ca.Sign(pub, pki.Identity{Kind: pki.KindWorkload, Cluster: "eu", Name: "ingress"}, time.Now())
			if err != nil {
				return err
			}
			send(&v1.WorkloadUpdate{Msg: &v1.WorkloadUpdate_CertPem{CertPem: string(cert)}})
		case *v1.WorkloadMessage_AcquireLease:
			send(&v1.WorkloadUpdate{Msg: &v1.WorkloadUpdate_Lease{Lease: m.AcquireLease}})
		case *v1.WorkloadMessage_AcmeChallenge:
			f.mu.Lock()
			f.puts = append(f.puts, m.AcmeChallenge.GetToken())
			f.mu.Unlock()
			f.feed.Put(stream.Key("acme_challenges", m.AcmeChallenge.GetToken()), stream.Wrap(m.AcmeChallenge))
		case *v1.WorkloadMessage_DeleteAcmeChallenge:
			f.mu.Lock()
			f.deletes = append(f.deletes, m.DeleteAcmeChallenge)
			f.mu.Unlock()
			f.feed.Delete(stream.Key("acme_challenges", m.DeleteAcmeChallenge))
		case *v1.WorkloadMessage_Certificate:
			f.feed.Put(stream.Key("certificates", m.Certificate.GetHost()), stream.Wrap(m.Certificate))
		}
	}
}

type edge struct {
	mgr         *fakeManager
	p           *pkitest.PKI
	http, https string
}

func freeAddr(t *testing.T) string {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	return ln.Addr().String()
}

func waitFor(t *testing.T, what string, timeout time.Duration, cond func() bool) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for !cond() {
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for %s", what)
		}
		time.Sleep(50 * time.Millisecond)
	}
}

// startEdge runs a fake Manager whose feed starts with items and an
// ingress subscribed to it.
func startEdge(t *testing.T, cfg Config, items map[string]*v1.Resource) *edge {
	t.Helper()
	p := pkitest.New(t)
	mgr := &fakeManager{ca: p.CA, feed: stream.NewFeed()}
	mgr.feed.Sync("", items)
	path, h := atellarv1connect.NewManagerServiceHandler(mgr)
	mux := http.NewServeMux()
	mux.Handle(path, h)
	srv := httptest.NewUnstartedServer(mux)
	srv.EnableHTTP2 = true
	srv.TLS = pki.ServerConfig(p.KeyPair(t, pki.Identity{Kind: pki.KindManager, Cluster: "eu", Name: "manager"}), nil)
	srv.StartTLS()
	t.Cleanup(srv.Close)

	if cfg.HTTP == "" {
		cfg.HTTP, cfg.HTTPS = freeAddr(t), freeAddr(t)
	}
	e := &edge{mgr: mgr, p: p, http: cfg.HTTP, https: cfg.HTTPS}
	w := &stream.Workload{Manager: srv.Listener.Addr().String(), Token: "t", CAPEM: p.CA.PEM, Node: "n1"}
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	log := discard
	if testing.Verbose() {
		log = slog.New(slog.NewTextHandler(os.Stderr, nil))
	}
	go func() { done <- Run(ctx, cfg, w, log) }()
	t.Cleanup(func() {
		cancel()
		if err := <-done; err != nil {
			t.Errorf("Run: %v", err)
		}
	})
	waitFor(t, "https listener", 10*time.Second, func() bool {
		c, err := net.Dial("tcp", e.https)
		if err == nil {
			c.Close()
		}
		return err == nil
	})
	return e
}

// client speaks HTTPS to the edge for any host, trusting roots.
func (e *edge) client(roots *x509.CertPool) *http.Client {
	return &http.Client{
		Transport: &http.Transport{
			TLSClientConfig:   &tls.Config{RootCAs: roots},
			ForceAttemptHTTP2: true,
			DialContext: func(ctx context.Context, network, _ string) (net.Conn, error) {
				return (&net.Dialer{}).DialContext(ctx, network, e.https)
			},
		},
		CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
	}
}

// startOrigin runs the agent side of the tunnel on 127.0.0.1, where every
// test backend is a local container.
func startOrigin(t *testing.T, p *pkitest.PKI) {
	t.Helper()
	ln, err := net.Listen("tcp", net.JoinHostPort("127.0.0.1", strconv.Itoa(origin.Port)))
	if err != nil {
		t.Skipf("origin port %d busy: %v", origin.Port, err)
	}
	t.Cleanup(func() { ln.Close() })
	kp := p.KeyPair(t, pki.Identity{Kind: pki.KindNode, Cluster: "eu", Name: "n1", SANs: []string{"127.0.0.1"}})
	s := &origin.Server{KeyPair: kp, CAPEM: p.CA.PEM, Lookup: func(origin.Target) (origin.Route, bool) { return origin.Route{}, true }, Log: discard}
	go s.Serve(ln)
}

func backendOf(t *testing.T, addr string) *v1.IngressBackend {
	t.Helper()
	ap := netip.MustParseAddrPort(addr)
	return &v1.IngressBackend{NodeBackboneIp: "127.0.0.1", NamespaceId: 1, Ip: ap.Addr().String(), Port: int32(ap.Port()), Local: true}
}

// TestEdge sends HTTPS, HTTP, WebSocket-style upgrades, TLS-ALPN-01 and
// TCP through the edge and real origin tunnels to local backends.
func TestEdge(t *testing.T) {
	web := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Header.Get("Upgrade") == "echo":
			c, rw, err := http.NewResponseController(w).Hijack()
			if err != nil {
				return
			}
			defer c.Close()
			rw.WriteString("HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n")
			rw.Flush()
			io.Copy(c, rw)
		case r.URL.Path == "/slow":
			time.Sleep(3 * time.Second)
		default:
			fmt.Fprintf(w, "%s %s %s", r.Host, r.URL.Path, r.Header.Get("X-Forwarded-Proto"))
		}
	}))
	t.Cleanup(web.Close)
	db, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { db.Close() })
	go func() {
		for {
			c, err := db.Accept()
			if err != nil {
				return
			}
			go func() {
				defer c.Close()
				data, _ := io.ReadAll(c)
				c.Write(data)
			}()
		}
	}()

	certPEM, keyPEM := selfSigned(t, "app.test", time.Now().Add(365*24*time.Hour))
	tcpPort := netip.MustParseAddrPort(freeAddr(t)).Port()
	httpRoute := func(name, path string, timeout int32) *v1.Resource {
		return stream.Wrap(&v1.IngressRoute{
			Name: name, Protocol: v1.IngressProtocol_INGRESS_PROTOCOL_HTTP, Host: "app.test", Path: path, TimeoutSeconds: timeout,
			Backends: []*v1.IngressBackend{backendOf(t, web.Listener.Addr().String())},
		})
	}
	e := startEdge(t, Config{ACMEDirectory: "https://127.0.0.1:1/directory"}, map[string]*v1.Resource{
		"ingress_routes/web/site": httpRoute("web/site", "/", 0),
		"ingress_routes/web/slow": httpRoute("web/slow", "/slow", 1),
		"ingress_routes/db/pg": stream.Wrap(&v1.IngressRoute{
			Name: "db/pg", Protocol: v1.IngressProtocol_INGRESS_PROTOCOL_TCP, Port: int32(tcpPort), ProxyProtocol: true,
			Backends: []*v1.IngressBackend{backendOf(t, db.Addr().String())},
		}),
		"certificates/app.test": stream.Wrap(&v1.Certificate{Host: "app.test", CertPem: certPEM, KeyPem: keyPEM}),
	})
	startOrigin(t, e.p)
	roots := x509.NewCertPool()
	roots.AppendCertsFromPEM([]byte(certPEM))
	client := e.client(roots)

	t.Run("https", func(t *testing.T) {
		var res *http.Response
		waitFor(t, "routes", 10*time.Second, func() bool {
			res, err = client.Get("https://app.test/hello")
			return err == nil && res.StatusCode == http.StatusOK
		})
		body, _ := io.ReadAll(res.Body)
		res.Body.Close()
		if res.ProtoMajor != 2 || string(body) != "app.test /hello https" {
			t.Fatalf("got %s %q", res.Proto, body)
		}
	})
	t.Run("unknown host", func(t *testing.T) {
		_, err := client.Get("https://nope.test/")
		if err == nil {
			t.Fatal("handshake for a host without certificate succeeded")
		}
	})
	t.Run("timeout", func(t *testing.T) {
		res, err := client.Get("https://app.test/slow")
		if err != nil {
			t.Fatal(err)
		}
		res.Body.Close()
		if res.StatusCode != http.StatusGatewayTimeout {
			t.Fatalf("status %d, want 504", res.StatusCode)
		}
	})
	t.Run("upgrade", func(t *testing.T) {
		c, err := tls.Dial("tcp", e.https, &tls.Config{RootCAs: roots, ServerName: "app.test", NextProtos: []string{"http/1.1"}})
		if err != nil {
			t.Fatal(err)
		}
		defer c.Close()
		io.WriteString(c, "GET /ws HTTP/1.1\r\nHost: app.test\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n")
		br := bufio.NewReader(c)
		res, err := http.ReadResponse(br, nil)
		if err != nil || res.StatusCode != http.StatusSwitchingProtocols {
			t.Fatalf("upgrade: %v %v", res, err)
		}
		io.WriteString(c, "ping")
		buf := make([]byte, 4)
		if _, err := io.ReadFull(br, buf); err != nil || string(buf) != "ping" {
			t.Fatalf("echo %q, %v", buf, err)
		}
	})
	t.Run("http", func(t *testing.T) {
		noRedirect := &http.Client{CheckRedirect: client.CheckRedirect}
		res, err := noRedirect.Get("http://" + e.http + "/x?y=1")
		if err != nil {
			t.Fatal(err)
		}
		res.Body.Close()
		host, _, _ := net.SplitHostPort(e.http)
		if res.StatusCode != http.StatusPermanentRedirect || res.Header.Get("Location") != "https://"+host+"/x?y=1" {
			t.Fatalf("got %d %q", res.StatusCode, res.Header.Get("Location"))
		}
	})
	t.Run("tls-alpn-01", func(t *testing.T) {
		key, _, _ := pki.NewKey()
		ac := &acme.Client{Key: key}
		ka, _ := ac.HTTP01ChallengeResponse("tok")
		chal, err := challengeOf(ac, &acme.Challenge{Type: "tls-alpn-01", Token: "tok"}, "alpn.test")
		if err != nil || chal.GetKeyAuthorization() != ka {
			t.Fatalf("challenge %v, %v", chal, err)
		}
		e.mgr.feed.Put("acme_challenges/tok", stream.Wrap(chal))
		var cs tls.ConnectionState
		waitFor(t, "challenge certificate", 10*time.Second, func() bool {
			c, err := tls.Dial("tcp", e.https, &tls.Config{InsecureSkipVerify: true, ServerName: "alpn.test", NextProtos: []string{acme.ALPNProto}})
			if err != nil {
				return false
			}
			cs = c.ConnectionState()
			c.Close()
			return true
		})
		idPeAcmeIdentifier := asn1.ObjectIdentifier{1, 3, 6, 1, 5, 5, 7, 1, 31}
		if cs.NegotiatedProtocol != acme.ALPNProto || !slices.ContainsFunc(cs.PeerCertificates[0].Extensions, func(x pkix.Extension) bool { return x.Id.Equal(idPeAcmeIdentifier) }) {
			t.Fatalf("protocol %q, extensions %v", cs.NegotiatedProtocol, cs.PeerCertificates[0].Extensions)
		}
	})
	t.Run("tcp", func(t *testing.T) {
		var c net.Conn
		waitFor(t, "tcp listener", 10*time.Second, func() bool {
			c, err = net.Dial("tcp4", net.JoinHostPort("127.0.0.1", strconv.Itoa(int(tcpPort))))
			return err == nil
		})
		defer c.Close()
		io.WriteString(c, "hello")
		c.(*net.TCPConn).CloseWrite()
		got, err := io.ReadAll(c)
		if err != nil {
			t.Fatal(err)
		}
		want := proxyHeader(c.LocalAddr().(*net.TCPAddr).AddrPort(), c.RemoteAddr().(*net.TCPAddr).AddrPort())
		if string(got) != string(want)+"hello" {
			t.Fatalf("backend got %q, want %q", got, string(want)+"hello")
		}
	})
}

// TestACME runs the order flow against an ACME server. With Pebble skipping
// validation (the challenge handlers have their own tests):
//
//	docker run --rm -d --name atellar-pebble -e PEBBLE_VA_ALWAYS_VALID=1 -e PEBBLE_VA_NOSLEEP=1 -p 14000:14000 ghcr.io/letsencrypt/pebble:latest
//	docker cp atellar-pebble:/test/certs/pebble.minica.pem /tmp/pebble.pem
//	ATELLAR_TEST_ACME_DIRECTORY=https://localhost:14000/dir ATELLAR_TEST_ACME_CA=/tmp/pebble.pem go test -run TestACME ./internal/ingress
//
// For real validation, run Pebble with a -dnsserver that resolves every
// name to this machine and its httpPort/tlsPort, and set
// ATELLAR_TEST_ACME_HTTP and ATELLAR_TEST_ACME_HTTPS to listen there.
func TestACME(t *testing.T) {
	dir, caFile := os.Getenv("ATELLAR_TEST_ACME_DIRECTORY"), os.Getenv("ATELLAR_TEST_ACME_CA")
	if dir == "" || caFile == "" {
		t.Skip("ATELLAR_TEST_ACME_DIRECTORY and ATELLAR_TEST_ACME_CA are not set")
	}
	ca, err := os.ReadFile(caFile)
	if err != nil {
		t.Fatal(err)
	}
	const host = "shop.atellar.test"
	cfg := Config{ACMEDirectory: dir, ACMECA: ca, ACMEEmail: "ops@atellar.test", HTTP: os.Getenv("ATELLAR_TEST_ACME_HTTP"), HTTPS: os.Getenv("ATELLAR_TEST_ACME_HTTPS")}
	e := startEdge(t, cfg, map[string]*v1.Resource{
		"ingress_routes/web/shop": stream.Wrap(&v1.IngressRoute{Name: "web/shop", Protocol: v1.IngressProtocol_INGRESS_PROTOCOL_HTTP, Host: host, Path: "/"}),
	})
	var issued *v1.Certificate
	waitFor(t, "certificate", 3*time.Minute, func() bool {
		r, ok := e.mgr.feed.Get(stream.Key("certificates", host))
		issued = r.GetCertificate()
		return ok
	})
	pair, err := tls.X509KeyPair([]byte(issued.GetCertPem()), []byte(issued.GetKeyPem()))
	if err != nil {
		t.Fatal(err)
	}
	if err := pair.Leaf.VerifyHostname(host); err != nil || len(pair.Certificate) < 2 {
		t.Fatalf("leaf %v, chain of %d: %v", pair.Leaf.DNSNames, len(pair.Certificate), err)
	}
	// The edge serves it, and the order's challenges are gone.
	waitFor(t, "served certificate", 10*time.Second, func() bool {
		c, err := tls.Dial("tcp", e.https, &tls.Config{InsecureSkipVerify: true, ServerName: host})
		if err != nil {
			return false
		}
		defer c.Close()
		return string(c.ConnectionState().PeerCertificates[0].Raw) == string(pair.Leaf.Raw)
	})
	e.mgr.mu.Lock()
	defer e.mgr.mu.Unlock()
	slices.Sort(e.mgr.puts)
	slices.Sort(e.mgr.deletes)
	if len(e.mgr.puts) == 0 || !slices.Equal(e.mgr.puts, e.mgr.deletes) {
		t.Fatalf("challenges put %v, deleted %v", e.mgr.puts, e.mgr.deletes)
	}
}
