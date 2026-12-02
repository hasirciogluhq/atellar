// Package ingress is the edge proxy (atellar ingress), a system DaemonSet
// on ingress nodes: HTTPS with certificates from ACME, HTTP to HTTPS
// redirects and L4 TCP listeners. It holds only what its Manager pushes
// (routes, certificates, ACME challenges) and reaches backends in any
// cluster through origin tunnels to their nodes.
package ingress

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"log/slog"
	"net"
	"net/http"
	"net/http/httputil"
	"sync"
	"sync/atomic"
	"time"

	"golang.org/x/crypto/acme"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/network/origin"
	"github.com/hasirciogluhq/atellar/internal/pki"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

// Config of the ingress process.
type Config struct {
	HTTP, HTTPS   string // listen addresses
	ACMEDirectory string
	ACMEEmail     string
	// ACMECA is PEM trusted for the ACME server instead of the system
	// roots, such as Pebble's in tests.
	ACMECA []byte
}

type server struct {
	cfg  Config
	w    *stream.Workload
	log  *slog.Logger
	acme *http.Client

	table   atomic.Pointer[table]
	changed chan struct{}
	// out carries messages to the Manager; replies arrive on certReplies
	// (tunnel certificates) and leases (granted ACME leases).
	out         chan *v1.WorkloadMessage
	certReplies chan string
	leases      chan string

	dialer *origin.Dialer
	proxy  *httputil.ReverseProxy
	tcp    map[int]net.Listener // only the watch loop uses it

	accountMu sync.Mutex
	account   *acme.Client

	mu      sync.Mutex
	leaseAt map[string]time.Time // last grant per host
	owning  map[string]bool      // hosts with a running own loop
}

// Run serves until ctx ends, following the routes of the Manager in w.
// The last routes and certificates keep being served while the Manager is
// unreachable.
func Run(ctx context.Context, cfg Config, w *stream.Workload, log *slog.Logger) error {
	acmeClient := http.DefaultClient
	if len(cfg.ACMECA) > 0 {
		pool := x509.NewCertPool()
		if !pool.AppendCertsFromPEM(cfg.ACMECA) {
			return errors.New("ingress: no certificate in the ACME CA PEM")
		}
		acmeClient = &http.Client{Transport: &http.Transport{TLSClientConfig: &tls.Config{RootCAs: pool}}}
	}
	s := &server{
		cfg: cfg, w: w, log: log, acme: acmeClient,
		changed: make(chan struct{}, 1), out: make(chan *v1.WorkloadMessage),
		certReplies: make(chan string, 4), leases: make(chan string, 64),
		tcp: map[int]net.Listener{}, leaseAt: map[string]time.Time{}, owning: map[string]bool{},
	}
	s.table.Store(build(nil, log))
	s.proxy = s.newProxy()

	sctx, cancel := context.WithCancelCause(ctx)
	defer cancel(nil)
	go func() { cancel(s.follow(sctx)) }()
	kp, err := s.clientCert(sctx)
	if err != nil {
		if ctx.Err() != nil {
			return nil
		}
		if sctx.Err() != nil {
			return context.Cause(sctx)
		}
		return err
	}
	if s.dialer, err = origin.NewDialer(kp, w.CAPEM); err != nil {
		return err
	}
	httpLn, err := net.Listen("tcp", cfg.HTTP)
	if err != nil {
		return err
	}
	httpsLn, err := net.Listen("tcp", cfg.HTTPS)
	if err != nil {
		httpLn.Close()
		return err
	}
	errLog := slog.NewLogLogger(log.Handler(), slog.LevelDebug)
	httpSrv := &http.Server{Handler: http.HandlerFunc(s.serveHTTP), ReadHeaderTimeout: 10 * time.Second, ErrorLog: errLog}
	httpsSrv := &http.Server{
		Handler: http.HandlerFunc(s.serveHTTPS), TLSConfig: s.tlsConfig(),
		ReadHeaderTimeout: 10 * time.Second, IdleTimeout: 2 * time.Minute, ErrorLog: errLog,
	}
	go func() { cancel(httpSrv.Serve(httpLn)) }()
	go func() { cancel(httpsSrv.ServeTLS(httpsLn, "", "")) }()
	defer httpSrv.Close()
	defer httpsSrv.Close()
	log.Info("ingress serving", "http", httpLn.Addr(), "https", httpsLn.Addr())
	s.watch(sctx)
	if ctx.Err() != nil {
		return nil
	}
	return context.Cause(sctx)
}

// follow keeps the table in sync with the Manager. After a reconnect the
// old table stays until the new snapshot is complete.
func (s *server) follow(ctx context.Context) error {
	m := stream.NewMirror()
	kinds := []string{"ingress_routes", "certificates", "acme_challenges"}
	return s.w.Subscribe(ctx, s.log, kinds, s.out, m.Reset, func(u *v1.WorkloadUpdate) {
		switch msg := u.Msg.(type) {
		case *v1.WorkloadUpdate_CertPem:
			select {
			case s.certReplies <- msg.CertPem:
			default:
			}
		case *v1.WorkloadUpdate_Lease:
			select {
			case s.leases <- msg.Lease:
			default:
			}
		case *v1.WorkloadUpdate_Changes:
			wasSynced := m.Synced()
			changed := len(m.Apply(msg.Changes)) > 0
			if !m.Synced() || (wasSynced && !changed) {
				return
			}
			s.table.Store(build(m.Items(), s.log))
			if !wasSynced {
				s.log.Info("ingress synced", "items", len(m.Items()))
			}
			select {
			case s.changed <- struct{}{}:
			default:
			}
		}
	})
}

// watch follows table changes and ACME leases until ctx ends: it opens
// and closes TCP listeners and asks for the leases of hosts that need a
// certificate (renewing those it holds).
func (s *server) watch(ctx context.Context) {
	tick := time.NewTicker(leaseRenew)
	defer tick.Stop()
	defer func() {
		for _, ln := range s.tcp {
			ln.Close()
		}
	}()
	for {
		select {
		case <-ctx.Done():
			return
		case host := <-s.leases:
			s.granted(ctx, host)
			continue
		case <-s.changed:
		case <-tick.C:
		}
		s.syncTCP()
		s.requestLeases(ctx)
	}
}

// send queues msg for the Manager; it waits while the stream is down.
func (s *server) send(ctx context.Context, msg *v1.WorkloadMessage) error {
	select {
	case s.out <- msg:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

// clientCert gets the tunnel client certificate from the Manager, waiting
// for it to be reachable, and renews it the same way before it expires.
func (s *server) clientCert(ctx context.Context) (*pki.KeyPair, error) {
	var mu sync.Mutex
	issue := func(ctx context.Context) ([]byte, []byte, error) {
		ctx, cancel := context.WithTimeout(ctx, 30*time.Second)
		defer cancel()
		mu.Lock()
		defer mu.Unlock()
		key, keyPEM, err := pki.NewKey()
		if err != nil {
			return nil, nil, err
		}
		csr, err := pki.NewCSR(key)
		if err != nil {
			return nil, nil, err
		}
		if err := s.send(ctx, &v1.WorkloadMessage{Msg: &v1.WorkloadMessage_CsrPem{CsrPem: string(csr)}}); err != nil {
			return nil, nil, err
		}
		for {
			select {
			case <-ctx.Done():
				return nil, nil, ctx.Err()
			case certPEM := <-s.certReplies:
				// Replies are not correlated: skip one to an earlier request.
				if _, err := tls.X509KeyPair([]byte(certPEM), keyPEM); err == nil {
					return []byte(certPEM), keyPEM, nil
				}
			}
		}
	}
	for {
		certPEM, keyPEM, err := issue(ctx)
		if err == nil {
			return pki.NewKeyPair(certPEM, keyPEM, s.w.CAPEM, func() ([]byte, []byte, error) { return issue(ctx) })
		}
		if ctx.Err() != nil {
			return nil, ctx.Err()
		}
		s.log.Warn("ingress: tunnel certificate", "err", err)
	}
}
