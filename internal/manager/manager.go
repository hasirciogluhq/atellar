// Package manager is the Manager process, the brain of one cluster: it
// keeps one stream to the Hub, serves the agents and system workloads of
// its cluster, runs the workload controllers, schedules containers, tracks
// node health and computes the paths between nodes.
//
// Replicas share a store; the one holding the lease is the leader and does
// everything, the others reject streams and wait. A leader that loses its
// lease exits so its supervisor restarts it as a standby.
package manager

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"net"
	"net/http"
	"net/netip"
	"sync"
	"time"

	"connectrpc.com/connect"
	"golang.org/x/net/http2"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/api/atellar/v1/atellarv1connect"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/ipam"
	"github.com/hasirciogluhq/atellar/internal/manager/topology"
	"github.com/hasirciogluhq/atellar/internal/pki"
	"github.com/hasirciogluhq/atellar/internal/store"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

const (
	leaseName = "manager"
	leaseTTL  = 15 * time.Second
)

// Config of one Manager replica.
type Config struct {
	Listen string
	// Advertise is the host:port agents reach this replica on; a standby
	// sends agents the leader's.
	Advertise       string
	CredentialsPath string
}

// Manager is one Manager replica.
type Manager struct {
	cfg   Config
	store store.Store
	log   *slog.Logger
	now   func() time.Time
	kp    *pki.KeyPair
	hub   atellarv1connect.HubServiceClient
	keys  atellarv1connect.ApiKeyServiceClient

	mu    sync.Mutex
	creds *Credentials
	// leader is the advertise address of the current leader.
	leader string
	// mirror is the Hub's view for this cluster; hubSynced turns true at the
	// first complete snapshot since start. Workload controllers wait for it
	// so a Manager restarted while the Hub is down never removes anything.
	mirror    *stream.Mirror
	hubSynced bool
	// joined holds nodes that joined until the first Hub snapshot was
	// checked (nil after): the snapshot may predate them, so their absence
	// does not mean the Hub deleted them.
	joined    map[string]bool
	agents    map[string]*agentConn
	workloads map[*workloadConn]struct{}
	// logRoutes maps a log request to the node serving it.
	logRoutes map[string]string
	// heartbeat and peerSeen feed node states; health, reach and mapped
	// feed path computation. All come from agents.
	heartbeat map[string]time.Time
	peerSeen  map[string]time.Time
	health    map[[2]string]topology.Health
	reach     map[[2]string]netip.Addr
	// observed is the WireGuard endpoint of a node (second) as one of
	// its direct peers (first) sees it: its NAT mapping.
	observed map[[2]string]netip.AddrPort
	public   map[string]netip.Addr
	planner  topology.Planner
	plan     topology.Output
	pools    map[poolKey]*ipam.Allocator

	// up is this cluster's state streamed to the Hub; hubOut carries the
	// other messages to it.
	up     *stream.Feed
	hubOut chan *v1.ManagerMessage
	kick   chan struct{}
	// upReady closes when the state is complete enough to send to the Hub.
	started     time.Time
	upReady     chan struct{}
	upReadyOnce sync.Once
}

type poolKey struct {
	namespaceID uint32
	family      int
}

// New prepares a replica; Run starts it.
func New(cfg Config, s store.Store, log *slog.Logger) (*Manager, error) {
	creds, err := LoadCredentials(cfg.CredentialsPath)
	if err != nil {
		return nil, err
	}
	m := &Manager{
		cfg: cfg, store: s, log: log.With("cluster", creds.Cluster), now: time.Now, creds: creds,
		mirror: stream.NewMirror(), joined: map[string]bool{}, agents: map[string]*agentConn{}, workloads: map[*workloadConn]struct{}{},
		logRoutes: map[string]string{}, heartbeat: map[string]time.Time{}, peerSeen: map[string]time.Time{},
		health: map[[2]string]topology.Health{}, reach: map[[2]string]netip.Addr{}, observed: map[[2]string]netip.AddrPort{},
		public: map[string]netip.Addr{}, pools: map[poolKey]*ipam.Allocator{},
		up: stream.NewFeed(), hubOut: make(chan *v1.ManagerMessage, 256), kick: make(chan struct{}, 1),
		started: time.Now(), upReady: make(chan struct{}),
	}
	client, opt, err := creds.hubClient(m.apiKey)
	if err != nil {
		return nil, err
	}
	base := "https://" + creds.Hub
	m.hub = atellarv1connect.NewHubServiceClient(client, base, opt)
	m.keys = atellarv1connect.NewApiKeyServiceClient(client, base, opt)
	m.kp, err = pki.NewKeyPair([]byte(creds.CertPEM), []byte(creds.KeyPEM), []byte(creds.CAPEM), m.renewCert)
	if err != nil {
		return nil, fmt.Errorf("manager certificate: %w", err)
	}
	return m, nil
}

func (m *Manager) apiKey() string {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.creds.APIKey
}

func (m *Manager) cluster() string { return m.creds.Cluster }

// renewCert asks the Hub for a new certificate and saves it.
func (m *Manager) renewCert() ([]byte, []byte, error) {
	key, keyPEM, err := pki.NewKey()
	if err != nil {
		return nil, nil, err
	}
	csr, err := pki.NewCSR(key)
	if err != nil {
		return nil, nil, err
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	res, err := m.hub.IssueCertificate(ctx, connect.NewRequest(&v1.IssueCertificateRequest{CsrPem: string(csr)}))
	if err != nil {
		return nil, nil, err
	}
	certPEM := []byte(res.Msg.GetCertPem())
	m.saveCreds(func(c *Credentials) { c.CertPEM, c.KeyPEM = string(certPEM), string(keyPEM) })
	return certPEM, keyPEM, nil
}

// renewKey replaces the Hub API key well before it expires.
func (m *Manager) renewKey(ctx context.Context) {
	t := time.NewTicker(auth.KeyTTL / 3)
	defer t.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-t.C:
			res, err := m.keys.RenewApiKey(ctx, connect.NewRequest(&v1.RenewApiKeyRequest{}))
			if err != nil {
				m.log.Warn("renew api key", "err", err)
				continue
			}
			m.saveCreds(func(c *Credentials) { c.APIKey = res.Msg.GetSecret() })
		}
	}
}

func (m *Manager) saveCreds(change func(*Credentials)) {
	m.mu.Lock()
	next := *m.creds
	change(&next)
	m.creds = &next
	m.mu.Unlock()
	if err := next.Save(m.cfg.CredentialsPath); err != nil {
		m.log.Error("save credentials", "err", err)
	}
}

// Handler serves the agent and workload API.
func (m *Manager) Handler() http.Handler {
	mux := http.NewServeMux()
	path, h := atellarv1connect.NewManagerServiceHandler(managerService{m},
		connect.WithInterceptors(auth.Interceptor(m.authenticate, atellarv1connect.ManagerServiceRegisterNodeProcedure)))
	mux.Handle(path, h)
	return mux
}

// authenticate accepts node and workload tokens signed with the cluster
// key. A node must still exist: deleting it in the Hub revokes it.
func (m *Manager) authenticate(_ context.Context, cred string) (*auth.Principal, error) {
	c, err := auth.Verify(m.creds.ClusterKey, cred, m.now())
	if err != nil || c.Cluster != m.cluster() {
		return nil, auth.ErrInvalid
	}
	p := &auth.Principal{Type: c.Type, Name: c.Name, Cluster: c.Cluster, Expires: time.Unix(c.Expires, 0)}
	switch c.Type {
	case v1.SubjectType_SUBJECT_TYPE_NODE:
		if !m.nodeKnown(c.Name) {
			return nil, auth.ErrInvalid
		}
		p.Scopes = auth.NodeScopes
	case v1.SubjectType_SUBJECT_TYPE_WORKLOAD:
		p.Scopes = auth.WorkloadScopes[c.Name]
	default:
		return nil, auth.ErrInvalid
	}
	return p, nil
}

// nodeKnown reports whether a node may connect. Nodes deleted in the Hub
// are removed from the store (revokeNode).
func (m *Manager) nodeKnown(name string) bool {
	_, err := m.store.Get(context.Background(), store.Nodes, "", name)
	return err == nil
}

// isLeader reports whether this replica serves streams; otherwise it
// returns the leader's address for the error.
func (m *Manager) isLeader() (bool, string) {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.leader == m.cfg.Advertise, m.leader
}

func (m *Manager) notLeader() error {
	_, leader := m.isLeader()
	err := connect.NewError(connect.CodeUnavailable, fmt.Errorf("not the leader; connect to %s", leader))
	err.Meta().Set(stream.LeaderHeader, leader)
	return err
}

// Run serves until ctx ends or leadership is lost.
func (m *Manager) Run(ctx context.Context) error {
	ln, err := net.Listen("tcp", m.cfg.Listen)
	if err != nil {
		return err
	}
	srv := &http.Server{Handler: m.Handler(), TLSConfig: pki.ServerConfig(m.kp, nil), ReadHeaderTimeout: 10 * time.Second}
	if err := http2.ConfigureServer(srv, nil); err != nil {
		return err
	}
	ctx, cancel := context.WithCancelCause(ctx)
	defer cancel(nil)
	go func() {
		if err := srv.ServeTLS(ln, "", ""); !errors.Is(err, http.ErrServerClosed) {
			cancel(err)
		}
	}()
	go func() {
		<-ctx.Done()
		_ = srv.Close()
	}()
	m.log.Info("manager listening", "addr", ln.Addr())

	if err := m.lead(ctx); err != nil {
		return err
	}
	m.log.Info("leading cluster")
	go m.keepLease(ctx, cancel)
	go m.renewKey(ctx)
	go stream.Follow(ctx, []string{m.creds.Hub}, m.log, func(ctx context.Context, _ string) error { return m.syncHub(ctx) })
	go m.probeLoop(ctx)
	m.loop(ctx)
	if err := context.Cause(ctx); !errors.Is(err, context.Canceled) {
		return err
	}
	return nil
}

// lead blocks until this replica holds the lease.
func (m *Manager) lead(ctx context.Context) error {
	for {
		holder, err := m.store.AcquireLease(ctx, leaseName, m.cfg.Advertise, leaseTTL)
		if err == nil {
			m.mu.Lock()
			m.leader = holder
			m.mu.Unlock()
			if holder == m.cfg.Advertise {
				return nil
			}
		}
		select {
		case <-ctx.Done():
			return context.Cause(ctx)
		case <-time.After(leaseTTL / 3):
		}
	}
}

func (m *Manager) keepLease(ctx context.Context, cancel context.CancelCauseFunc) {
	t := time.NewTicker(leaseTTL / 3)
	defer t.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-t.C:
			holder, err := m.store.AcquireLease(ctx, leaseName, m.cfg.Advertise, leaseTTL)
			if err == nil && holder != m.cfg.Advertise {
				cancel(errors.New("lost the leader lease"))
				return
			}
		}
	}
}

func (m *Manager) nodeTable() store.Table[*v1.Node] {
	return store.Table[*v1.Node]{S: m.store, Kind: store.Nodes}
}

func (m *Manager) containerTable() store.Table[*v1.Container] {
	return store.Table[*v1.Container]{S: m.store, Kind: store.Containers}
}

func (m *Manager) jobTable() store.Table[*v1.Job] {
	return store.Table[*v1.Job]{S: m.store, Kind: store.Jobs}
}

// trigger schedules a reconcile pass.
func (m *Manager) trigger() {
	select {
	case m.kick <- struct{}{}:
	default:
	}
}
