package ingress

import (
	"context"
	"crypto/tls"
	"io"
	"net"
	"net/http"
	"net/http/httputil"
	"net/url"
	"strings"
	"time"

	"golang.org/x/crypto/acme"
)

const challengePath = "/.well-known/acme-challenge/"

// serveHTTP answers HTTP-01 challenges and redirects everything else to
// HTTPS.
func (s *server) serveHTTP(w http.ResponseWriter, r *http.Request) {
	if token, ok := strings.CutPrefix(r.URL.Path, challengePath); ok {
		ka := s.table.Load().tokens[token]
		if ka == "" {
			http.NotFound(w, r)
			return
		}
		w.Header().Set("Content-Type", "text/plain")
		io.WriteString(w, ka)
		return
	}
	host := (&url.URL{Host: r.Host}).Hostname()
	if strings.Contains(host, ":") {
		host = "[" + host + "]"
	}
	http.Redirect(w, r, "https://"+host+r.URL.RequestURI(), http.StatusPermanentRedirect)
}

func (s *server) tlsConfig() *tls.Config {
	return &tls.Config{
		MinVersion:     tls.VersionTLS12,
		NextProtos:     []string{"h2", "http/1.1", acme.ALPNProto},
		GetCertificate: func(hello *tls.ClientHelloInfo) (*tls.Certificate, error) { return s.table.Load().certificate(hello) },
	}
}

// proxied is the route of a request and the timer of its timeout.
type proxied struct {
	route *route
	timer *time.Timer
}

type proxiedKey struct{}

// serveHTTPS proxies a request to its route's backends. The route's
// timeout ends the request unless the response headers arrive first.
func (s *server) serveHTTPS(w http.ResponseWriter, r *http.Request) {
	rt := s.table.Load().match(normalHost((&url.URL{Host: r.Host}).Hostname()), r.URL.Path)
	if rt == nil {
		http.NotFound(w, r)
		return
	}
	ctx, cancel := context.WithCancel(r.Context())
	defer cancel()
	p := &proxied{route: rt, timer: time.AfterFunc(rt.timeout, cancel)}
	defer p.timer.Stop()
	s.proxy.ServeHTTP(w, r.WithContext(context.WithValue(ctx, proxiedKey{}, p)))
}

// newProxy sends requests as HTTP/1.1 through origin tunnels. Connections
// are pooled per route (the URL host is the route key) and new ones go to
// the route's current backends.
func (s *server) newProxy() *httputil.ReverseProxy {
	return &httputil.ReverseProxy{
		Rewrite: func(pr *httputil.ProxyRequest) {
			p := pr.In.Context().Value(proxiedKey{}).(*proxied)
			pr.Out.URL.Scheme, pr.Out.URL.Host = "http", p.route.key
			pr.Out.Host = pr.In.Host
			pr.SetXForwarded()
		},
		Transport: &http.Transport{
			DialContext: func(ctx context.Context, _, addr string) (net.Conn, error) {
				host, _, _ := net.SplitHostPort(addr)
				rt := s.table.Load().byKey[host]
				if rt == nil {
					return nil, errNoBackend
				}
				return s.dial(ctx, rt)
			},
			MaxIdleConnsPerHost: 32,
			IdleConnTimeout:     90 * time.Second,
		},
		ModifyResponse: func(res *http.Response) error {
			res.Request.Context().Value(proxiedKey{}).(*proxied).timer.Stop()
			return nil
		},
		ErrorHandler: func(w http.ResponseWriter, r *http.Request, err error) {
			status := http.StatusBadGateway
			if !r.Context().Value(proxiedKey{}).(*proxied).timer.Stop() {
				status = http.StatusGatewayTimeout
			}
			s.log.Debug("ingress: proxy", "host", r.Host, "path", r.URL.Path, "err", err)
			w.WriteHeader(status)
		},
	}
}

// dial opens a tunnel to one of rt's backends, trying the next one when a
// node refuses or cannot reach its container.
func (s *server) dial(ctx context.Context, rt *route) (net.Conn, error) {
	err := errNoBackend
	for _, b := range candidates(rt.backends) {
		var c net.Conn
		if c, err = s.dialer.Dial(ctx, b.node, b.target); err == nil {
			return c, nil
		}
	}
	return nil, err
}
