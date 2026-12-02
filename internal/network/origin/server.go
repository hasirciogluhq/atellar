// Package origin is the ingress tunnel between the edge (atellar ingress) and
// the nodes running the backends. The Server runs in the agent on every node
// and splices tunnel streams to local containers through their VRF; the
// Dialer runs in the ingress process and opens one stream per client
// connection over one multiplexed HTTP/2 connection per node.
//
// A stream is an HTTP/2 CONNECT request over TLS 1.3 with mutual
// authentication: :authority is the container address as ip:port (IPv6 in
// brackets) and the Atellar-Namespace header holds the decimal namespace ID.
// The server answers 200 and then carries the bytes, 403 when the target is
// not a container on its node and 502 when the container cannot be dialed.
package origin

import (
	"context"
	"crypto/tls"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"net/netip"
	"slices"
	"strconv"

	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/pki"
)

// Port is where the Server listens on the node's backbone IP.
const Port = 7473

const namespaceHeader = "Atellar-Namespace"

// Target is a container address in a namespace.
type Target struct {
	NamespaceID uint32
	IP          netip.Addr
	Port        uint16
}

// Route is how the host reaches a local container's routing domain: a socket
// bound to the domain's VRF device and marked with its conntrack zone.
type Route struct {
	VRF  string
	Zone uint16
}

// Server accepts tunnels from the ingress workload. It presents the node
// certificate in KeyPair and trusts client certificates signed by CAPEM.
type Server struct {
	KeyPair *pki.KeyPair
	CAPEM   []byte
	// Lookup reports how to reach t when it is a container on this node.
	// It is called concurrently. An empty VRF dials without a VRF binding.
	Lookup func(t Target) (Route, bool)
	Log    *slog.Logger
}

// Serve accepts connections on ln until it is closed. Tunnels already open
// keep running.
func (s *Server) Serve(ln net.Listener) error {
	cfg := pki.ServerConfig(s.KeyPair, s.CAPEM)
	cfg.MinVersion = tls.VersionTLS13
	cfg.VerifyConnection = s.verifyClient
	var protos http.Protocols
	protos.SetHTTP2(true)
	srv := &http.Server{
		Handler:   http.HandlerFunc(s.tunnel),
		TLSConfig: cfg,
		Protocols: &protos,
		ErrorLog:  slog.NewLogLogger(s.Log.Handler(), slog.LevelDebug),
	}
	return srv.ServeTLS(ln, "", "")
}

// verifyClient admits only workloads that hold the ingress scope.
func (s *Server) verifyClient(cs tls.ConnectionState) error {
	id, err := pki.IdentityOf(cs.PeerCertificates[0])
	if err != nil {
		return err
	}
	if id.Kind != pki.KindWorkload || !slices.Contains(auth.WorkloadScopes[id.Name], string(auth.WorkloadEdge)) {
		s.Log.Warn("origin: rejected client", "kind", id.Kind, "cluster", id.Cluster, "name", id.Name)
		return fmt.Errorf("origin: %s %s/%s may not open tunnels", id.Kind, id.Cluster, id.Name)
	}
	return nil
}

func (s *Server) tunnel(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodConnect {
		http.Error(w, "CONNECT only", http.StatusMethodNotAllowed)
		return
	}
	t, err := parseTarget(r)
	if err != nil {
		http.Error(w, err.Error(), http.StatusBadRequest)
		return
	}
	route, ok := s.Lookup(t)
	if !ok {
		http.Error(w, "target is not on this node", http.StatusForbidden)
		return
	}
	c, err := route.DialContext(r.Context(), "tcp", netip.AddrPortFrom(t.IP, t.Port).String())
	if err != nil {
		s.Log.Debug("origin: dial container", "namespace", t.NamespaceID, "addr", r.Host, "err", err)
		http.Error(w, "container unreachable", http.StatusBadGateway)
		return
	}
	defer c.Close()
	rc := http.NewResponseController(w)
	w.WriteHeader(http.StatusOK)
	if rc.Flush() != nil {
		return
	}

	// The client's END_STREAM becomes a FIN to the container. The container's
	// FIN ends the response, which ends the whole stream: an HTTP/2 handler
	// cannot keep reading the request after it returns.
	done := make(chan struct{})
	go func() {
		defer close(done)
		if _, err := io.Copy(c, r.Body); err != nil {
			c.Close()
			return
		}
		c.(*net.TCPConn).CloseWrite()
	}()
	io.Copy(flushWriter{w, rc}, c)
	c.Close()
	r.Body.Close()
	<-done
}

func parseTarget(r *http.Request) (Target, error) {
	ap, err := netip.ParseAddrPort(r.Host)
	if err != nil || ap.Addr().Zone() != "" {
		return Target{}, fmt.Errorf("bad target %q", r.Host)
	}
	ns, err := strconv.ParseUint(r.Header.Get(namespaceHeader), 10, 32)
	if err != nil {
		return Target{}, fmt.Errorf("bad %s header: %w", namespaceHeader, err)
	}
	return Target{NamespaceID: uint32(ns), IP: ap.Addr(), Port: ap.Port()}, nil
}

// DialContext connects from the host into the route's domain.
func (r Route) DialContext(ctx context.Context, network, addr string) (net.Conn, error) {
	d := net.Dialer{}
	if r.VRF != "" {
		d.Control = bindControl(r)
	}
	return d.DialContext(ctx, network, addr)
}

// flushWriter sends every write to the client at once.
type flushWriter struct {
	w  io.Writer
	rc *http.ResponseController
}

func (f flushWriter) Write(p []byte) (int, error) {
	n, err := f.w.Write(p)
	if err == nil {
		err = f.rc.Flush()
	}
	return n, err
}
