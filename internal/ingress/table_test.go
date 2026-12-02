package ingress

import (
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"encoding/pem"
	"io"
	"log/slog"
	"math/big"
	"net/netip"
	"testing"
	"time"

	"golang.org/x/crypto/acme"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/network/origin"
	"github.com/hasirciogluhq/atellar/internal/pki"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

var discard = slog.New(slog.NewTextHandler(io.Discard, nil))

// selfSigned returns a certificate for host and its key as PEM.
func selfSigned(t *testing.T, host string, notAfter time.Time) (string, string) {
	t.Helper()
	key, keyPEM, err := pki.NewKey()
	if err != nil {
		t.Fatal(err)
	}
	tmpl := &x509.Certificate{SerialNumber: big.NewInt(1), DNSNames: []string{host}, NotBefore: time.Now().Add(-time.Hour), NotAfter: notAfter}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, key.Public(), key)
	if err != nil {
		t.Fatal(err)
	}
	return string(pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der})), string(keyPEM)
}

func tableOf(t *testing.T, msgs ...*v1.Resource) *table {
	t.Helper()
	m := map[string]*v1.Resource{}
	for i, r := range msgs {
		m[string(rune('a'+i))] = r
	}
	return build(m, discard)
}

func httpRoute(name, host, path string) *v1.Resource {
	return stream.Wrap(&v1.IngressRoute{Name: name, Protocol: v1.IngressProtocol_INGRESS_PROTOCOL_HTTP, Host: host, Path: path})
}

func TestMatch(t *testing.T) {
	tb := tableOf(t,
		httpRoute("web/root", "example.com", "/"),
		httpRoute("web/api", "example.com", "/api"),
		httpRoute("web/v2", "example.com", "/api/v2/"),
		httpRoute("web/other", "other.com", "/static"),
	)
	for _, tc := range []struct {
		host, path, want string
	}{
		{"example.com", "/", "web.root"},
		{"example.com", "/index.html", "web.root"},
		{"example.com", "/api", "web.api"},
		{"example.com", "/api/users", "web.api"},
		{"example.com", "/apix", "web.root"},
		{"example.com", "/api/v2/x", "web.v2"},
		{"example.com", "/api/v2", "web.api"},
		{"other.com", "/static/a.css", "web.other"},
		{"other.com", "/", ""},
		{"unknown.com", "/", ""},
	} {
		got := ""
		if r := tb.match(tc.host, tc.path); r != nil {
			got = r.key
		}
		if got != tc.want {
			t.Errorf("match(%q, %q) = %q, want %q", tc.host, tc.path, got, tc.want)
		}
	}
}

func TestBuildRoutes(t *testing.T) {
	tb := tableOf(t,
		stream.Wrap(&v1.IngressRoute{Name: "db/pg", Protocol: v1.IngressProtocol_INGRESS_PROTOCOL_TCP, Port: 5432, ProxyProtocol: true, Backends: []*v1.IngressBackend{
			{NodeBackboneIp: "10.0.0.1", NamespaceId: 7, Ip: "10.128.0.5", Port: 5432},
			{NodeBackboneIp: "bad", Ip: "10.128.0.6", Port: 5432},
			{NodeBackboneIp: "10.0.0.2", Ip: "10.128.0.7", Port: 0},
		}}),
		stream.Wrap(&v1.IngressRoute{Name: "web/site", Host: "example.com", Path: "/", TimeoutSeconds: 5}),
	)
	pg := tb.tcp[5432]
	want := backend{node: netip.MustParseAddr("10.0.0.1"), target: origin.Target{NamespaceID: 7, IP: netip.MustParseAddr("10.128.0.5"), Port: 5432}}
	if pg == nil || !pg.proxyProtocol || pg.timeout != defaultTCPTimeout || len(pg.backends) != 1 || pg.backends[0] != want {
		t.Fatalf("tcp route = %+v", pg)
	}
	if site := tb.byKey["web.site"]; site == nil || site.timeout != 5*time.Second {
		t.Fatalf("http route = %+v", site)
	}
}

func TestCandidates(t *testing.T) {
	b := func(i int, local bool) backend {
		return backend{node: netip.AddrFrom4([4]byte{10, 0, 0, byte(i)}), local: local}
	}
	for _, tc := range []struct {
		name   string
		in     []backend
		locals int
		want   int
	}{
		{"none", nil, 0, 0},
		{"remote only", []backend{b(1, false), b(2, false)}, 0, 2},
		{"local first", []backend{b(1, false), b(2, true), b(3, false), b(4, true)}, 2, 3},
		{"capped", []backend{b(1, true), b(2, true), b(3, true), b(4, true), b(5, true)}, 3, 3},
	} {
		t.Run(tc.name, func(t *testing.T) {
			seen := map[netip.Addr]bool{}
			for range 50 {
				got := candidates(tc.in)
				if len(got) != tc.want {
					t.Fatalf("got %d backends, want %d", len(got), tc.want)
				}
				for i, c := range got {
					if c.local != (i < tc.locals) {
						t.Fatalf("order %v: local backends must come first", got)
					}
				}
				if len(got) > 0 {
					seen[got[0].node] = true
				}
			}
			if tc.locals > 1 && len(seen) < 2 {
				t.Fatalf("first choice never varied: %v", seen)
			}
		})
	}
}

func TestCertificate(t *testing.T) {
	certA, keyA := selfSigned(t, "a.example.com", time.Now().Add(90*24*time.Hour))
	certB, keyB := selfSigned(t, "b.example.com", time.Now().Add(10*24*time.Hour))
	alpnCert, alpnKey := selfSigned(t, "a.example.com", time.Now().Add(time.Hour))
	tb := tableOf(t,
		stream.Wrap(&v1.Certificate{Host: "a.example.com", CertPem: certA, KeyPem: keyA}),
		stream.Wrap(&v1.Certificate{Host: "b.example.com", CertPem: certB, KeyPem: keyB}),
		stream.Wrap(&v1.Certificate{Host: "broken.example.com", CertPem: "x", KeyPem: "y"}),
		stream.Wrap(&v1.AcmeChallenge{Token: "tok", KeyAuthorization: "tok.thumb", Host: "a.example.com", CertPem: alpnCert, KeyPem: alpnKey}),
	)
	for _, tc := range []struct {
		name   string
		sni    string
		protos []string
		want   string // PEM of the expected leaf, "" for an error
	}{
		{"by sni", "a.example.com", []string{"h2"}, certA},
		{"case and dot", "B.Example.Com.", nil, certB},
		{"unknown", "c.example.com", nil, ""},
		{"no sni", "", nil, ""},
		{"broken", "broken.example.com", nil, ""},
		{"tls-alpn-01", "a.example.com", []string{acme.ALPNProto}, alpnCert},
		{"tls-alpn-01 without challenge", "b.example.com", []string{acme.ALPNProto}, ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			c, err := tb.certificate(&tls.ClientHelloInfo{ServerName: tc.sni, SupportedProtos: tc.protos})
			if tc.want == "" {
				if err == nil {
					t.Fatal("want an error")
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			block, _ := pem.Decode([]byte(tc.want))
			if string(c.Certificate[0]) != string(block.Bytes) {
				t.Fatal("wrong certificate")
			}
		})
	}
	now := time.Now()
	for host, want := range map[string]bool{"a.example.com": false, "b.example.com": true, "c.example.com": true} {
		if got := tb.needsCert(host, now); got != want {
			t.Errorf("needsCert(%s) = %v, want %v", host, got, want)
		}
	}
}
