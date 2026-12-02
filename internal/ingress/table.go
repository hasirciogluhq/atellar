package ingress

import (
	"cmp"
	"crypto/tls"
	"errors"
	"fmt"
	"log/slog"
	"math/rand/v2"
	"net/netip"
	"slices"
	"strings"
	"time"

	"golang.org/x/crypto/acme"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/network/origin"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

const (
	defaultHTTPTimeout = 60 * time.Second
	defaultTCPTimeout  = time.Hour
	// maxAttempts bounds the backends one connection tries.
	maxAttempts = 3
)

// table is everything the ingress serves, rebuilt from the Manager's feed
// on every change and swapped atomically.
type table struct {
	hosts  map[string][]*route // HTTP routes by host, longest path first
	byKey  map[string]*route   // HTTP routes by key
	tcp    map[int]*route      // TCP routes by public port
	certs  map[string]*tls.Certificate
	tokens map[string]string           // HTTP-01: token -> key authorization
	alpn   map[string]*tls.Certificate // TLS-ALPN-01 certificates by host
}

type route struct {
	// key names the route as a host name (namespace.name): the HTTP
	// transport pools backend connections per route by it.
	key           string
	path          string
	timeout       time.Duration
	proxyProtocol bool
	backends      []backend
}

type backend struct {
	node   netip.Addr
	target origin.Target
	local  bool
}

func build(items map[string]*v1.Resource, log *slog.Logger) *table {
	t := &table{
		hosts: map[string][]*route{}, byKey: map[string]*route{}, tcp: map[int]*route{},
		certs: map[string]*tls.Certificate{}, tokens: map[string]string{}, alpn: map[string]*tls.Certificate{},
	}
	for _, r := range items {
		switch o := stream.Unwrap(r).(type) {
		case *v1.IngressRoute:
			rt := newRoute(o)
			if o.GetProtocol() == v1.IngressProtocol_INGRESS_PROTOCOL_TCP {
				if rt.timeout == 0 {
					rt.timeout = defaultTCPTimeout
				}
				t.tcp[int(o.GetPort())] = rt
				continue
			}
			if rt.timeout == 0 {
				rt.timeout = defaultHTTPTimeout
			}
			t.hosts[o.GetHost()] = append(t.hosts[o.GetHost()], rt)
			t.byKey[rt.key] = rt
		case *v1.Certificate:
			pair, err := tls.X509KeyPair([]byte(o.GetCertPem()), []byte(o.GetKeyPem()))
			if err != nil {
				log.Warn("ingress: bad certificate", "host", o.GetHost(), "err", err)
				continue
			}
			t.certs[o.GetHost()] = &pair
		case *v1.AcmeChallenge:
			t.tokens[o.GetToken()] = o.GetKeyAuthorization()
			if o.GetCertPem() == "" {
				continue
			}
			pair, err := tls.X509KeyPair([]byte(o.GetCertPem()), []byte(o.GetKeyPem()))
			if err != nil {
				log.Warn("ingress: bad challenge certificate", "host", o.GetHost(), "err", err)
				continue
			}
			t.alpn[o.GetHost()] = &pair
		}
	}
	for _, rs := range t.hosts {
		slices.SortFunc(rs, func(a, b *route) int { return cmp.Compare(len(b.path), len(a.path)) })
	}
	return t
}

func newRoute(o *v1.IngressRoute) *route {
	rt := &route{
		key:           strings.ReplaceAll(o.GetName(), "/", "."),
		path:          o.GetPath(),
		timeout:       time.Duration(o.GetTimeoutSeconds()) * time.Second,
		proxyProtocol: o.GetProxyProtocol(),
	}
	for _, b := range o.GetBackends() {
		node, err1 := netip.ParseAddr(b.GetNodeBackboneIp())
		ip, err2 := netip.ParseAddr(b.GetIp())
		if err1 != nil || err2 != nil || b.GetPort() <= 0 || b.GetPort() > 65535 {
			continue
		}
		rt.backends = append(rt.backends, backend{
			node: node, target: origin.Target{NamespaceID: b.GetNamespaceId(), IP: ip, Port: uint16(b.GetPort())}, local: b.GetLocal(),
		})
	}
	return rt
}

// match returns the route of host with the longest path prefix of path.
// Prefixes match whole segments: /api matches /api and /api/x, not /apix.
func (t *table) match(host, path string) *route {
	for _, r := range t.hosts[host] {
		if rest, ok := strings.CutPrefix(path, r.path); ok && (rest == "" || rest[0] == '/' || strings.HasSuffix(r.path, "/")) {
			return r
		}
	}
	return nil
}

// certificate picks the certificate for a TLS handshake by SNI; ACME
// validators (offering acme-tls/1) get the host's challenge certificate.
func (t *table) certificate(hello *tls.ClientHelloInfo) (*tls.Certificate, error) {
	host := normalHost(hello.ServerName)
	if slices.Contains(hello.SupportedProtos, acme.ALPNProto) {
		if c := t.alpn[host]; c != nil {
			return c, nil
		}
		return nil, fmt.Errorf("no acme-tls/1 challenge for %q", host)
	}
	if c := t.certs[host]; c != nil {
		return c, nil
	}
	return nil, fmt.Errorf("no certificate for %q", host)
}

// needsCert reports whether host has no certificate or one due for renewal.
func (t *table) needsCert(host string, now time.Time) bool {
	c := t.certs[host]
	return c == nil || c.Leaf.NotAfter.Sub(now) < renewBefore
}

var errNoBackend = errors.New("no backend")

// candidates returns the backends one connection tries in order: local
// ones (same cluster) first, each group in random order.
func candidates(bs []backend) []backend {
	out := slices.Clone(bs)
	rand.Shuffle(len(out), func(i, j int) { out[i], out[j] = out[j], out[i] })
	slices.SortStableFunc(out, func(a, b backend) int {
		switch {
		case a.local == b.local:
			return 0
		case a.local:
			return -1
		}
		return 1
	})
	return out[:min(len(out), maxAttempts)]
}

// normalHost lowercases a host name and drops a trailing dot.
func normalHost(h string) string {
	return strings.ToLower(strings.TrimSuffix(h, "."))
}
