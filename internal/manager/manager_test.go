package manager

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/x509"
	"encoding/pem"
	"io"
	"log/slog"
	"math/big"
	"net"
	"net/netip"
	"path/filepath"
	"sync"
	"testing"
	"time"

	"connectrpc.com/connect"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/api/atellar/v1/atellarv1connect"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/hub"
	"github.com/hasirciogluhq/atellar/internal/pki"
	"github.com/hasirciogluhq/atellar/internal/store/memory"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

func freeAddr(t *testing.T) string {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	return ln.Addr().String()
}

func waitFor(t *testing.T, what string, cond func() bool) {
	t.Helper()
	deadline := time.Now().Add(20 * time.Second)
	for !cond() {
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for %s", what)
		}
		time.Sleep(50 * time.Millisecond)
	}
}

// failureLog collects log output and prints it only when the test fails.
func failureLog(t *testing.T) io.Writer {
	l := &lockedBuffer{}
	t.Cleanup(func() {
		if t.Failed() {
			l.mu.Lock()
			defer l.mu.Unlock()
			t.Log("\n" + l.b.String())
		}
	})
	return l
}

type lockedBuffer struct {
	mu sync.Mutex
	b  bytes.Buffer
}

func (l *lockedBuffer) Write(p []byte) (int, error) {
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.b.Write(p)
}

// fakeAgent is the agent side of a Manager stream.
type fakeAgent struct {
	bidi   *connect.BidiStreamForClient[v1.AgentMessage, v1.AgentUpdate]
	state  *stream.Feed
	mu     sync.Mutex
	mirror *stream.Mirror
}

// item returns the desired resource under key.
func (a *fakeAgent) item(key string) *v1.Resource {
	a.mu.Lock()
	defer a.mu.Unlock()
	return a.mirror.Items()[key]
}

// container returns the first container with an address.
func (a *fakeAgent) container() *v1.Container {
	a.mu.Lock()
	defer a.mu.Unlock()
	for _, r := range a.mirror.Items() {
		if c, ok := stream.Unwrap(r).(*v1.Container); ok && c.GetStatus().GetIpv4() != "" {
			return c
		}
	}
	return nil
}

// TestCluster runs a Hub, a Manager and a fake agent: join, deploy, and
// see the container scheduled, addressed and reported back to the Hub.
func TestCluster(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	t.Cleanup(cancel)
	log := slog.New(slog.NewTextHandler(failureLog(t), nil))

	hcfg := hub.DefaultConfig()
	hcfg.Listen, hcfg.AdminToken, hcfg.SecretKeys = freeAddr(t), "admin", [][]byte{bytes.Repeat([]byte{1}, 32)}
	h, err := hub.New(ctx, hcfg, memory.New(), log)
	if err != nil {
		t.Fatal(err)
	}
	go func() { _ = h.Run(ctx) }()
	client, err := pki.HTTPClient(h.CAPEM())
	if err != nil {
		t.Fatal(err)
	}
	admin := connect.WithInterceptors(auth.Bearer(func() string { return "admin" }))
	hubURL := "https://" + hcfg.Listen
	tokens := atellarv1connect.NewJoinTokenServiceClient(client, hubURL, admin)
	var mt *connect.Response[v1.CreateJoinTokenResponse]
	waitFor(t, "hub", func() bool {
		mt, err = tokens.CreateJoinToken(ctx, connect.NewRequest(&v1.CreateJoinTokenRequest{JoinToken: &v1.JoinToken{Kind: v1.JoinTokenKind_JOIN_TOKEN_KIND_MANAGER, Cluster: "eu"}}))
		return err == nil
	})

	creds, err := Join(ctx, hcfg.Listen, mt.Msg.GetSecret(), mt.Msg.GetCaCertHash())
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "manager.json")
	if err := creds.Save(path); err != nil {
		t.Fatal(err)
	}
	mcfg := Config{Listen: freeAddr(t), CredentialsPath: path}
	mcfg.Advertise = mcfg.Listen
	m, err := New(mcfg, memory.New(), log)
	if err != nil {
		t.Fatal(err)
	}
	go func() { _ = m.Run(ctx) }()

	// Join a node through the Manager.
	nt, err := tokens.CreateJoinToken(ctx, connect.NewRequest(&v1.CreateJoinTokenRequest{JoinToken: &v1.JoinToken{Kind: v1.JoinTokenKind_JOIN_TOKEN_KIND_NODE, Cluster: "eu"}}))
	if err != nil {
		t.Fatal(err)
	}
	key, _, _ := pki.NewKey()
	csr, _ := pki.NewCSR(key)
	mgrURL := "https://" + mcfg.Listen
	var reg *connect.Response[v1.RegisterNodeResponse]
	waitFor(t, "manager", func() bool {
		reg, err = atellarv1connect.NewManagerServiceClient(client, mgrURL).RegisterNode(ctx, connect.NewRequest(&v1.RegisterNodeRequest{
			Token: nt.Msg.GetSecret(), Name: "n1", CsrPem: string(csr), WireguardPublicKey: "wg1",
		}))
		return err == nil
	})

	nodeToken := reg.Msg.GetApiKey()
	agentClient := atellarv1connect.NewManagerServiceClient(client, mgrURL, connect.WithInterceptors(auth.Bearer(func() string { return nodeToken })))
	a := &fakeAgent{bidi: agentClient.Sync(ctx), state: stream.NewFeed(), mirror: stream.NewMirror()}
	a.state.Put("nodes//n1", stream.Wrap(&v1.Node{Meta: &v1.Meta{Name: "n1"}, Status: &v1.NodeStatus{
		Addresses: []string{"10.0.0.5/24"}, Capacity: &v1.NodeResources{CpuMillis: 4000, MemoryBytes: 8 << 30},
		RuntimeClasses: []v1.RuntimeClass{v1.RuntimeClass_RUNTIME_CLASS_RUNC}, LastHeartbeat: timestamppb.Now(),
	}}))
	go func() {
		_ = a.state.Serve(ctx, func(c *v1.Changes) error {
			return a.bidi.Send(&v1.AgentMessage{Msg: &v1.AgentMessage_State{State: c}})
		})
	}()
	go func() {
		for {
			u, err := a.bidi.Receive()
			if err != nil {
				return
			}
			if c := u.GetChanges(); c != nil {
				a.mu.Lock()
				a.mirror.Apply(c)
				a.mu.Unlock()
			}
		}
	}()

	// Deploy and wait for the container to reach the node with addresses.
	nsc := atellarv1connect.NewNamespaceServiceClient(client, hubURL, admin)
	if _, err := nsc.CreateNamespace(ctx, connect.NewRequest(&v1.CreateNamespaceRequest{Namespace: &v1.Namespace{Meta: &v1.Meta{Name: "web"}}})); err != nil {
		t.Fatal(err)
	}
	clusters := atellarv1connect.NewClusterServiceClient(client, hubURL, admin)
	waitFor(t, "cluster connected", func() bool {
		c, err := clusters.GetCluster(ctx, connect.NewRequest(&v1.GetRequest{Name: "eu"}))
		return err == nil && c.Msg.GetStatus().GetConnected()
	})
	deps := atellarv1connect.NewDeploymentServiceClient(client, hubURL, admin)
	if _, err := deps.CreateDeployment(ctx, connect.NewRequest(&v1.CreateDeploymentRequest{Deployment: &v1.Deployment{
		Meta: &v1.Meta{Name: "api", Namespace: "web"}, Replicas: 1,
		Template: &v1.Template{Labels: map[string]string{"app": "api"}, Spec: &v1.ContainerSpec{Image: "nginx"}},
	}})); err != nil {
		t.Fatal(err)
	}
	var placed *v1.Container
	waitFor(t, "container on the node", func() bool {
		placed = a.container()
		return placed != nil
	})
	if placed.GetStatus().GetNode() != "n1" || placed.GetOwner() != "deployment/api" {
		t.Fatalf("placed container = %v", placed)
	}
	if a4 := netip.MustParseAddr(placed.GetStatus().GetIpv4()); !netip.MustParsePrefix("10.128.0.0/9").Contains(a4) {
		t.Fatalf("ipv4 %s outside the default pool", a4)
	}
	cfg := a.item("cluster_config/eu")
	if cfg.GetClusterConfig().GetBackboneIp() != reg.Msg.GetBackboneIp() {
		t.Fatalf("cluster config = %v", cfg)
	}

	// Report it running and ready: the Hub sees the container and the
	// Deployment's status.
	running := proto.Clone(placed).(*v1.Container)
	running.Status.Phase, running.Status.Ready = v1.ContainerPhase_CONTAINER_PHASE_RUNNING, true
	a.state.Put(stream.ObjectKey("containers", running), stream.Wrap(running))
	waitFor(t, "deployment ready in the hub", func() bool {
		d, err := deps.GetDeployment(ctx, connect.NewRequest(&v1.GetRequest{Namespace: "web", Name: "api"}))
		return err == nil && d.Msg.GetStatus().GetReadyReplicas() == 1
	})
	ctrs := atellarv1connect.NewContainerServiceClient(client, hubURL, admin)
	hc, err := ctrs.GetContainer(ctx, connect.NewRequest(&v1.GetRequest{Namespace: "web", Name: placed.GetMeta().GetName()}))
	if err != nil || hc.Msg.GetStatus().GetPhase() != v1.ContainerPhase_CONTAINER_PHASE_RUNNING || hc.Msg.GetStatus().GetNode() != "n1" {
		t.Fatalf("hub container = %v, %v", hc, err)
	}

	// Scaling down removes the container from the node and the Hub.
	d, _ := deps.GetDeployment(ctx, connect.NewRequest(&v1.GetRequest{Namespace: "web", Name: "api"}))
	d.Msg.Replicas = 0
	if _, err := deps.UpdateDeployment(ctx, connect.NewRequest(d.Msg)); err != nil {
		t.Fatal(err)
	}
	waitFor(t, "container removed", func() bool {
		onNode := a.item(stream.ObjectKey("containers", placed)) != nil
		_, err := ctrs.GetContainer(ctx, connect.NewRequest(&v1.GetRequest{Namespace: "web", Name: placed.GetMeta().GetName()}))
		return !onNode && connect.CodeOf(err) == connect.CodeNotFound
	})

	testIngressWorkload(ctx, t, client, hubURL, mgrURL, admin, creds)
}

// testIngressWorkload subscribes as the ingress workload: it gets the
// routes, takes the ACME lease of a host (another holder is refused), and
// its challenge and certificate come back through its feed.
func testIngressWorkload(ctx context.Context, t *testing.T, client connect.HTTPClient, hubURL, mgrURL string, admin connect.ClientOption, creds *Credentials) {
	const host = "shop.example.com"
	ings := atellarv1connect.NewIngressServiceClient(client, hubURL, admin)
	if _, err := ings.CreateIngress(ctx, connect.NewRequest(&v1.CreateIngressRequest{Ingress: &v1.Ingress{
		Meta: &v1.Meta{Name: "site", Namespace: "web"}, Host: host, Service: "api", ServicePort: 80,
	}})); err != nil {
		t.Fatal(err)
	}
	token := auth.WorkloadToken(creds.ClusterKey, "ingress", "eu", time.Now())
	bidi := atellarv1connect.NewManagerServiceClient(client, mgrURL, connect.WithInterceptors(auth.Bearer(func() string { return token }))).Subscribe(ctx)
	if err := bidi.Send(&v1.WorkloadMessage{Msg: &v1.WorkloadMessage_Subscribe{Subscribe: &v1.Subscribe{
		Kinds: []string{"ingress_routes", "certificates", "acme_challenges"}, Node: "n1",
	}}}); err != nil {
		t.Fatal(err)
	}
	var mu sync.Mutex
	mirror := stream.NewMirror()
	leases := make(chan string, 4)
	go func() {
		for {
			u, err := bidi.Receive()
			if err != nil {
				return
			}
			if l := u.GetLease(); l != "" {
				leases <- l
			}
			mu.Lock()
			mirror.Apply(u.GetChanges())
			mu.Unlock()
		}
	}()
	find := func(match func(proto.Message) bool) bool {
		mu.Lock()
		defer mu.Unlock()
		for _, r := range mirror.Items() {
			if match(stream.Unwrap(r)) {
				return true
			}
		}
		return false
	}
	send := func(msg *v1.WorkloadMessage) {
		t.Helper()
		if err := bidi.Send(msg); err != nil {
			t.Fatal(err)
		}
	}
	waitFor(t, "ingress route", func() bool {
		return find(func(m proto.Message) bool { r, ok := m.(*v1.IngressRoute); return ok && r.GetHost() == host })
	})

	send(&v1.WorkloadMessage{Msg: &v1.WorkloadMessage_AcquireLease{AcquireLease: host}})
	select {
	case l := <-leases:
		if l != host {
			t.Fatalf("lease for %q", l)
		}
	case <-time.After(10 * time.Second):
		t.Fatal("lease not granted")
	}
	hubAPI := atellarv1connect.NewHubServiceClient(client, hubURL, connect.WithInterceptors(auth.Bearer(func() string { return creds.APIKey })))
	for node, want := range map[string]bool{"n2": false, "n1": true} {
		res, err := hubAPI.AcquireAcmeLease(ctx, connect.NewRequest(&v1.AcquireAcmeLeaseRequest{Host: host, Node: node}))
		if err != nil || res.Msg.GetGranted() != want {
			t.Fatalf("lease for %s: %v, %v; want granted=%v", node, res, err, want)
		}
	}

	hasChallenge := func(m proto.Message) bool {
		c, ok := m.(*v1.AcmeChallenge)
		return ok && c.GetKeyAuthorization() == "tok.thumb"
	}
	send(&v1.WorkloadMessage{Msg: &v1.WorkloadMessage_AcmeChallenge{AcmeChallenge: &v1.AcmeChallenge{Token: "tok", KeyAuthorization: "tok.thumb", Host: host}}})
	waitFor(t, "challenge in the feed", func() bool { return find(hasChallenge) })
	send(&v1.WorkloadMessage{Msg: &v1.WorkloadMessage_DeleteAcmeChallenge{DeleteAcmeChallenge: "tok"}})
	waitFor(t, "challenge removed", func() bool { return !find(hasChallenge) })

	key, keyPEM, _ := pki.NewKey()
	tmpl := &x509.Certificate{SerialNumber: big.NewInt(1), DNSNames: []string{host}, NotBefore: time.Now(), NotAfter: time.Now().Add(time.Hour)}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, key.Public(), key)
	if err != nil {
		t.Fatal(err)
	}
	certPEM := string(pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}))
	send(&v1.WorkloadMessage{Msg: &v1.WorkloadMessage_Certificate{Certificate: &v1.Certificate{Host: host, CertPem: certPEM, KeyPem: string(keyPEM)}}})
	waitFor(t, "certificate in the feed", func() bool {
		return find(func(m proto.Message) bool {
			c, ok := m.(*v1.Certificate)
			return ok && c.GetHost() == host && c.GetCertPem() == certPEM && c.GetKeyPem() == string(keyPEM)
		})
	})
	ing, err := ings.GetIngress(ctx, connect.NewRequest(&v1.GetRequest{Namespace: "web", Name: "site"}))
	if err != nil || !ing.Msg.GetStatus().GetCertificateReady() {
		t.Fatalf("ingress = %v, %v; want certificate_ready", ing, err)
	}
}
