// Package hub is the Hub process: the multi-cluster brain. It serves the
// public API (gRPC, Connect and gRPC-Web on one port), owns namespaces, IP
// blocks, identity and the CA, places workloads on clusters, and keeps one
// sync stream per Manager.
package hub

import (
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"log/slog"
	"net"
	"net/http"
	"net/netip"
	"regexp"
	"sync"
	"time"

	"connectrpc.com/connect"
	"golang.org/x/net/http2"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/events"
	"github.com/hasirciogluhq/atellar/internal/pki"
	"github.com/hasirciogluhq/atellar/internal/store"
	"github.com/hasirciogluhq/atellar/internal/version"
)

// Config of a Hub process.
type Config struct {
	// Listen address, e.g. ":7440".
	Listen string
	// AdminToken is the bootstrap / break-glass credential.
	AdminToken string
	// SecretKeys encrypt Secrets and the CA key; the first one encrypts new
	// values, the others only decrypt (key rotation).
	SecretKeys [][]byte
	// SANs added to the Hub's server certificate.
	SANs []string
	// Address pools.
	DefaultPool4, DefaultPool6, ServicePool4, ServicePool6, BackbonePool netip.Prefix
	// Advertise is the address (host:port) other Hubs sharing the database
	// reach this one at; empty for a single Hub. Hubs sharing a database
	// need the same AdminToken and SecretKeys.
	Advertise string
	// SystemImage runs the DNS and ingress DaemonSets.
	SystemImage string
	// ACME settings of the ingress: directory URL (empty: Let's Encrypt),
	// account email, and the CA of the ACME server when it is not publicly
	// trusted (a test CA such as Pebble's).
	ACMEDirectory, ACMEEmail string
	ACMECA                   []byte
}

// DefaultConfig fills the pools.
func DefaultConfig() Config {
	return Config{
		Listen:       ":7440",
		DefaultPool4: netip.MustParsePrefix("10.128.0.0/9"),
		DefaultPool6: netip.MustParsePrefix("fd00:a7e1:1::/48"),
		ServicePool4: netip.MustParsePrefix("10.96.0.0/12"),
		ServicePool6: netip.MustParsePrefix("fd00:a7e1:2::/108"),
		BackbonePool: netip.MustParsePrefix("100.64.0.0/10"),
		SystemImage:  systemImage(),
	}
}

// systemImage is the release image of this build, so the system DaemonSets
// run the Hub's own version; development builds use the latest release.
func systemImage() string {
	if version.Version == "dev" {
		return "ghcr.io/hasirciogluhq/atellar:latest"
	}
	return "ghcr.io/hasirciogluhq/atellar:" + version.Version
}

// Hub serves the API and the Manager streams.
type Hub struct {
	cfg   Config
	store store.Store
	log   *slog.Logger
	ca    *pki.CA
	cert  *pki.KeyPair
	crypt *crypter
	now   func() time.Time
	authn connect.Interceptor
	flows *events.Broker[*v1.Flow]

	mu       sync.Mutex
	managers map[string]*managerConn // by cluster
	logs     map[string]chan *v1.LogData

	peerOnce sync.Once
	peerHTTP *http.Client
}

// New loads or creates the CA and seeds built-in objects.
func New(ctx context.Context, cfg Config, s store.Store, log *slog.Logger) (*Hub, error) {
	if cfg.AdminToken == "" {
		return nil, errors.New("admin token is required")
	}
	crypt, err := newCrypter(cfg.SecretKeys)
	if err != nil {
		return nil, err
	}
	h := &Hub{
		cfg: cfg, store: s, log: log, crypt: crypt, now: time.Now,
		flows:    events.NewBroker[*v1.Flow](),
		managers: map[string]*managerConn{},
		logs:     map[string]chan *v1.LogData{},
	}
	h.authn = auth.Interceptor(h.authenticate,
		"/atellar.v1.HubService/RegisterManager")
	if h.ca, err = h.loadCA(ctx); err != nil {
		return nil, fmt.Errorf("ca: %w", err)
	}
	if h.cert, err = h.issueOwnCert(); err != nil {
		return nil, err
	}
	if err := h.seed(ctx); err != nil {
		return nil, fmt.Errorf("seed: %w", err)
	}
	if err := h.reencryptSecrets(ctx); err != nil {
		return nil, fmt.Errorf("re-encrypt secrets: %w", err)
	}
	return h, nil
}

// CAPEM is the CA every component pins.
func (h *Hub) CAPEM() []byte { return h.ca.PEM }

// CAHash is the pin printed for join commands.
func (h *Hub) CAHash() string { return pki.Hash(h.ca.Cert) }

func (h *Hub) issueOwnCert() (*pki.KeyPair, error) {
	issue := func() ([]byte, []byte, error) {
		key, keyPEM, err := pki.NewKey()
		if err != nil {
			return nil, nil, err
		}
		certPEM, err := h.ca.Sign(key.Public(), pki.Identity{Kind: pki.KindHub, Name: "hub", SANs: h.cfg.SANs}, h.now())
		return certPEM, keyPEM, err
	}
	certPEM, keyPEM, err := issue()
	if err != nil {
		return nil, err
	}
	return pki.NewKeyPair(certPEM, keyPEM, h.ca.PEM, issue)
}

// loadCA reads the CA from the store or creates it once; replicas starting
// together serialize on a lease.
func (h *Hub) loadCA(ctx context.Context) (*pki.CA, error) {
	for {
		keys, err := h.store.ListKeys(ctx, "pki/")
		if err != nil {
			return nil, err
		}
		if cert, ok := keys["pki/ca.crt"]; ok {
			keyPEM, err := h.crypt.open(keys["pki/ca.key"])
			if err != nil {
				return nil, err
			}
			return pki.ParseCA(cert, keyPEM)
		}
		holder, err := h.store.AcquireLease(ctx, "pki-init", "hub", time.Minute)
		if err != nil {
			return nil, err
		}
		if holder != "hub" {
			time.Sleep(time.Second)
			continue
		}
		ca, keyPEM, err := pki.NewCA(h.now())
		if err != nil {
			return nil, err
		}
		if err := h.store.SetKey(ctx, "pki/ca.key", h.crypt.seal(keyPEM), 0); err != nil {
			return nil, err
		}
		if err := h.store.SetKey(ctx, "pki/ca.crt", ca.PEM, 0); err != nil {
			return nil, err
		}
		return ca, nil
	}
}

func (h *Hub) handlerOptions() []connect.HandlerOption {
	return []connect.HandlerOption{connect.WithInterceptors(h.authn, auditInterceptor(h))}
}

// Handler is the HTTP handler of every service.
func (h *Hub) Handler() http.Handler {
	mux := http.NewServeMux()
	h.mountKinds(mux)
	h.mountSpecial(mux)
	return mux
}

// Run serves until ctx ends.
func (h *Hub) Run(ctx context.Context) error {
	ln, err := net.Listen("tcp", h.cfg.Listen)
	if err != nil {
		return err
	}
	srv := &http.Server{Handler: h.Handler(), ReadHeaderTimeout: 10 * time.Second}
	tlsCfg := pki.ServerConfig(h.cert, nil)
	if err := http2.ConfigureServer(srv, nil); err != nil {
		return err
	}
	go h.background(ctx)
	go func() {
		<-ctx.Done()
		shutdown, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_ = srv.Shutdown(shutdown)
	}()
	h.log.Info("hub serving", "addr", ln.Addr().String(), "ca", h.CAHash())
	if err := srv.Serve(tls.NewListener(ln, tlsCfg)); !errors.Is(err, http.ErrServerClosed) {
		return err
	}
	return nil
}

// authenticate maps a bearer credential to a principal.
func (h *Hub) authenticate(ctx context.Context, cred string) (*auth.Principal, error) {
	if auth.Equal(cred, h.cfg.AdminToken) {
		return &auth.Principal{Type: v1.SubjectType_SUBJECT_TYPE_USER, Name: "admin", Scopes: auth.AdminScopes}, nil
	}
	if auth.IsSigned(cred) {
		// Node and workload tokens are only accepted by Managers.
		return nil, auth.ErrInvalid
	}
	key, err := store.Table[*v1.ApiKey]{S: h.store, Kind: store.ApiKeys}.Get(ctx, "", auth.Hash(cred))
	if errors.Is(err, store.ErrNotFound) {
		return nil, auth.ErrInvalid
	}
	if err != nil {
		return nil, err
	}
	if !h.now().Before(key.GetExpireTime().AsTime()) {
		return nil, auth.ErrInvalid
	}
	p := &auth.Principal{Type: key.GetSubjectType(), Name: key.GetSubject(), KeyHash: key.GetMeta().GetName(), Expires: key.GetExpireTime().AsTime()}
	switch key.GetSubjectType() {
	case v1.SubjectType_SUBJECT_TYPE_MANAGER:
		p.Cluster, p.Scopes = key.GetSubject(), auth.ManagerScopes
	case v1.SubjectType_SUBJECT_TYPE_USER:
		u, err := store.Table[*v1.User]{S: h.store, Kind: store.Users}.Get(ctx, "", key.GetSubject())
		if err != nil || u.GetDisabled() {
			return nil, auth.ErrInvalid
		}
	case v1.SubjectType_SUBJECT_TYPE_AUTOMATION:
	default:
		return nil, auth.ErrInvalid
	}
	return p, nil
}

// scopesFor returns the scopes of a principal in a namespace ("" = all).
func (h *Hub) scopesFor(ctx context.Context, p *auth.Principal, namespace string) ([]string, error) {
	if p.Scopes != nil {
		return p.Scopes, nil
	}
	bindings, err := store.Table[*v1.RoleBinding]{S: h.store, Kind: store.RoleBindings}.List(ctx, store.ListOptions{
		Fields: map[string]string{"subject_type": store.EnumName(p.Type), "subject": p.Name},
	})
	if err != nil {
		return nil, err
	}
	var scopes []string
	for _, b := range bindings {
		if b.GetScopeNamespace() != "" && b.GetScopeNamespace() != namespace {
			continue
		}
		role, err := store.Table[*v1.Role]{S: h.store, Kind: store.Roles}.Get(ctx, "", b.GetRole())
		if err != nil {
			continue
		}
		scopes = append(scopes, role.GetScopes()...)
	}
	return scopes, nil
}

// authorize allows an action on a kind in a namespace ("" = cluster-wide or
// every namespace). Deny by default.
func (h *Hub) authorize(ctx context.Context, kind, verb, namespace string) error {
	p := auth.From(ctx)
	if p == nil {
		return connect.NewError(connect.CodeUnauthenticated, errors.New("not authenticated"))
	}
	scopes, err := h.scopesFor(ctx, p, namespace)
	if err != nil {
		return storeErr(err)
	}
	if !auth.Allows(scopes, auth.KindAction(kind, verb)) {
		return connect.NewError(connect.CodePermissionDenied, fmt.Errorf("%s may not %s %s", p.Name, verb, kind))
	}
	return nil
}

// readable returns which namespaces a list or watch may show. With a
// namespace given it is a plain check; otherwise the caller sees every
// namespace it can read, which needs no binding lookup per object.
func (h *Hub) readable(ctx context.Context, k *store.Kind, namespace string) (func(string) bool, error) {
	if namespace != "" || !k.Namespaced {
		if err := h.authorize(ctx, k.Table, auth.Read, namespace); err != nil {
			return nil, err
		}
		return func(string) bool { return true }, nil
	}
	if h.authorize(ctx, k.Table, auth.Read, "") == nil {
		return func(string) bool { return true }, nil
	}
	cache := map[string]bool{}
	return func(ns string) bool {
		ok, seen := cache[ns]
		if !seen {
			ok = h.authorize(ctx, k.Table, auth.Read, ns) == nil
			cache[ns] = ok
		}
		return ok
	}, nil
}

var nameRE = regexp.MustCompile(`^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$`)

// validName accepts DNS labels, so every name works in DNS and as an ID part.
func validName(name string) error {
	if !nameRE.MatchString(name) {
		return fmt.Errorf("invalid name %q: lowercase letters, digits and '-', at most 63 characters", name)
	}
	return nil
}
