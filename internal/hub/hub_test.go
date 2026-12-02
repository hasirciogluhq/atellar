package hub

import (
	"bytes"
	"context"
	"crypto/tls"
	"crypto/x509"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"testing"

	"connectrpc.com/connect"
	"golang.org/x/net/http2"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/api/atellar/v1/atellarv1connect"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/pki"
	"github.com/hasirciogluhq/atellar/internal/store"
	"github.com/hasirciogluhq/atellar/internal/store/memory"
)

const adminToken = "admin-secret"

type testHub struct {
	h      *Hub
	store  store.Store
	url    string
	client *http.Client
}

func newTestHub(t *testing.T) *testHub { return newTestHubOn(t, memory.New()) }

// newTestHubOn starts a Hub on s; Hubs started on the same store share it
// like replicas sharing a database.
func newTestHubOn(t *testing.T, s store.Store) *testHub {
	t.Helper()
	cfg := DefaultConfig()
	cfg.AdminToken = adminToken
	cfg.SecretKeys = [][]byte{bytes.Repeat([]byte{7}, 32)}
	h, err := New(context.Background(), cfg, s, slog.New(slog.NewTextHandler(io.Discard, nil)))
	if err != nil {
		t.Fatal(err)
	}
	srv := httptest.NewUnstartedServer(h.Handler())
	srv.EnableHTTP2 = true
	srv.TLS = pki.ServerConfig(h.cert, nil)
	srv.StartTLS()
	t.Cleanup(srv.Close)
	h.cfg.Advertise = srv.Listener.Addr().String()
	ctx, cancel := context.WithCancel(context.Background())
	t.Cleanup(cancel)
	go h.background(ctx)

	pool := x509.NewCertPool()
	pool.AppendCertsFromPEM(h.CAPEM())
	client := &http.Client{Transport: &http2.Transport{TLSClientConfig: &tls.Config{RootCAs: pool, ServerName: pki.ServerName}}}
	return &testHub{h: h, store: s, url: srv.URL, client: client}
}

func (th *testHub) opts(cred string) connect.ClientOption {
	return connect.WithInterceptors(auth.Bearer(func() string { return cred }))
}

func code(err error) connect.Code {
	if err == nil {
		return 0
	}
	return connect.CodeOf(err)
}

func TestNamespaces(t *testing.T) {
	th := newTestHub(t)
	ctx := context.Background()
	c := atellarv1connect.NewNamespaceServiceClient(th.client, th.url, th.opts(adminToken))
	create := func(ns *v1.Namespace, reqID string) (*v1.Namespace, error) {
		res, err := c.CreateNamespace(ctx, connect.NewRequest(&v1.CreateNamespaceRequest{Namespace: ns, RequestId: reqID}))
		if err != nil {
			return nil, err
		}
		return res.Msg, nil
	}
	tests := []struct {
		name string
		ns   *v1.Namespace
		want connect.Code
	}{
		{"default", &v1.Namespace{Meta: &v1.Meta{Name: "team-a"}}, 0},
		{"private", &v1.Namespace{Meta: &v1.Meta{Name: "cust-1"}, NetworkType: v1.NetworkType_NETWORK_TYPE_PRIVATE,
			Cidrs: []string{"10.12.0.0/16", "fd12::/48"}, ServiceCidrs: []string{"10.13.0.0/24", "fd13::/112"}}, 0},
		{"private overlapping", &v1.Namespace{Meta: &v1.Meta{Name: "cust-2"}, NetworkType: v1.NetworkType_NETWORK_TYPE_PRIVATE,
			Cidrs: []string{"10.12.0.0/16", "fd12::/48"}, ServiceCidrs: []string{"10.13.0.0/24", "fd13::/112"}}, 0},
		{"private without v6", &v1.Namespace{Meta: &v1.Meta{Name: "cust-3"}, NetworkType: v1.NetworkType_NETWORK_TYPE_PRIVATE,
			Cidrs: []string{"10.12.0.0/16"}, ServiceCidrs: []string{"10.13.0.0/24", "fd13::/112"}}, connect.CodeInvalidArgument},
		{"default with cidrs", &v1.Namespace{Meta: &v1.Meta{Name: "bad"}, Cidrs: []string{"10.0.0.0/8"}}, connect.CodeInvalidArgument},
		{"bad name", &v1.Namespace{Meta: &v1.Meta{Name: "Bad_Name"}}, connect.CodeInvalidArgument},
		{"duplicate", &v1.Namespace{Meta: &v1.Meta{Name: "team-a"}}, connect.CodeAlreadyExists},
	}
	ids := map[uint32]bool{}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			ns, err := create(tt.ns, "")
			if code(err) != tt.want {
				t.Fatalf("code = %v (%v), want %v", code(err), err, tt.want)
			}
			if err == nil {
				if ns.GetNamespaceId() == 0 || ids[ns.GetNamespaceId()] {
					t.Fatalf("namespace ID %d is zero or reused", ns.GetNamespaceId())
				}
				ids[ns.GetNamespaceId()] = true
			}
		})
	}

	first, err := create(&v1.Namespace{Meta: &v1.Meta{Name: "retry"}}, "req-1")
	if err != nil {
		t.Fatal(err)
	}
	again, err := create(&v1.Namespace{Meta: &v1.Meta{Name: "retry"}}, "req-1")
	if err != nil || again.GetMeta().GetId() != first.GetMeta().GetId() {
		t.Fatalf("retry with request_id = %v, %v; want the first result", again, err)
	}

	got, err := c.GetNamespace(ctx, connect.NewRequest(&v1.GetRequest{Name: "cust-1"}))
	if err != nil {
		t.Fatal(err)
	}
	ns := got.Msg
	ns.NetworkType = v1.NetworkType_NETWORK_TYPE_DEFAULT
	if _, err := c.UpdateNamespace(ctx, connect.NewRequest(ns)); code(err) != connect.CodeInvalidArgument {
		t.Fatalf("changing the network type: %v", err)
	}
	ns.NetworkType, ns.InternetEgress = v1.NetworkType_NETWORK_TYPE_PRIVATE, true
	if _, err := c.UpdateNamespace(ctx, connect.NewRequest(ns)); err != nil {
		t.Fatalf("changing egress: %v", err)
	}
	if _, err := c.UpdateNamespace(ctx, connect.NewRequest(ns)); code(err) != connect.CodeAborted {
		t.Fatalf("stale update: %v", err)
	}
	if _, err := c.DeleteNamespace(ctx, connect.NewRequest(&v1.DeleteRequest{Name: auth.SystemNamespace})); code(err) != connect.CodeFailedPrecondition {
		t.Fatalf("deleting the system namespace: %v", err)
	}
	if _, err := atellarv1connect.NewNamespaceServiceClient(th.client, th.url).ListNamespaces(ctx, connect.NewRequest(&v1.ListRequest{})); code(err) != connect.CodeUnauthenticated {
		t.Fatalf("anonymous list: %v", err)
	}
}

func TestAuthorization(t *testing.T) {
	th := newTestHub(t)
	ctx := context.Background()
	admin := th.opts(adminToken)
	if _, err := atellarv1connect.NewUserServiceClient(th.client, th.url, admin).CreateUser(ctx, connect.NewRequest(&v1.CreateUserRequest{User: &v1.User{Meta: &v1.Meta{Name: "viv"}}})); err != nil {
		t.Fatal(err)
	}
	if _, err := atellarv1connect.NewRoleBindingServiceClient(th.client, th.url, admin).CreateRoleBinding(ctx, connect.NewRequest(&v1.CreateRoleBindingRequest{RoleBinding: &v1.RoleBinding{
		Meta: &v1.Meta{Name: "viv-viewer"}, SubjectType: v1.SubjectType_SUBJECT_TYPE_USER, Subject: "viv", Role: "viewer",
	}})); err != nil {
		t.Fatal(err)
	}
	key, err := atellarv1connect.NewApiKeyServiceClient(th.client, th.url, admin).CreateApiKey(ctx, connect.NewRequest(&v1.CreateApiKeyRequest{ApiKey: &v1.ApiKey{
		SubjectType: v1.SubjectType_SUBJECT_TYPE_USER, Subject: "viv",
	}}))
	if err != nil {
		t.Fatal(err)
	}
	viewer := th.opts(key.Msg.GetSecret())

	if _, err := atellarv1connect.NewNamespaceServiceClient(th.client, th.url, viewer).ListNamespaces(ctx, connect.NewRequest(&v1.ListRequest{})); err != nil {
		t.Fatalf("viewer list: %v", err)
	}
	if _, err := atellarv1connect.NewNamespaceServiceClient(th.client, th.url, viewer).CreateNamespace(ctx, connect.NewRequest(&v1.CreateNamespaceRequest{Namespace: &v1.Namespace{Meta: &v1.Meta{Name: "x"}}})); code(err) != connect.CodePermissionDenied {
		t.Fatalf("viewer create: %v", err)
	}
	if _, err := atellarv1connect.NewSecretServiceClient(th.client, th.url, viewer).ListSecrets(ctx, connect.NewRequest(&v1.ListRequest{Namespace: auth.SystemNamespace})); code(err) != connect.CodePermissionDenied {
		t.Fatalf("viewer secrets: %v", err)
	}
	who, err := atellarv1connect.NewApiKeyServiceClient(th.client, th.url, viewer).WhoAmI(ctx, connect.NewRequest(&v1.WhoAmIRequest{}))
	if err != nil || who.Msg.GetSubject() != "viv" {
		t.Fatalf("whoami = %v, %v", who, err)
	}
	renewed, err := atellarv1connect.NewApiKeyServiceClient(th.client, th.url, viewer).RenewApiKey(ctx, connect.NewRequest(&v1.RenewApiKeyRequest{}))
	if err != nil || renewed.Msg.GetSecret() == key.Msg.GetSecret() {
		t.Fatalf("renew = %v, %v", renewed, err)
	}
	if _, err := atellarv1connect.NewUserServiceClient(th.client, th.url, admin).DeleteUser(ctx, connect.NewRequest(&v1.DeleteRequest{Name: "viv"})); err != nil {
		t.Fatal(err)
	}
	if _, err := atellarv1connect.NewNamespaceServiceClient(th.client, th.url, th.opts(renewed.Msg.GetSecret())).ListNamespaces(ctx, connect.NewRequest(&v1.ListRequest{})); code(err) != connect.CodeUnauthenticated {
		t.Fatalf("key of a deleted user: %v", err)
	}

	audit, err := atellarv1connect.NewAuditServiceClient(th.client, th.url, admin).ListAudit(ctx, connect.NewRequest(&v1.ListAuditRequest{Subject: "viv"}))
	if err != nil || len(audit.Msg.GetItems()) == 0 {
		t.Fatalf("audit = %v, %v", audit, err)
	}
	if e := audit.Msg.GetItems()[len(audit.Msg.GetItems())-1]; e.GetResult() != connect.CodePermissionDenied.String() {
		t.Fatalf("oldest viv entry = %v, want the denied create", e)
	}
}

func csr(t *testing.T) string {
	t.Helper()
	key, _, err := pki.NewKey()
	if err != nil {
		t.Fatal(err)
	}
	b, err := pki.NewCSR(key)
	if err != nil {
		t.Fatal(err)
	}
	return string(b)
}

func TestJoinFlow(t *testing.T) {
	th := newTestHub(t)
	ctx := context.Background()
	admin := th.opts(adminToken)
	tokens := atellarv1connect.NewJoinTokenServiceClient(th.client, th.url, admin)
	mt, err := tokens.CreateJoinToken(ctx, connect.NewRequest(&v1.CreateJoinTokenRequest{JoinToken: &v1.JoinToken{
		Kind: v1.JoinTokenKind_JOIN_TOKEN_KIND_MANAGER, Cluster: "eu", MaxUses: 1,
	}}))
	if err != nil {
		t.Fatal(err)
	}
	if mt.Msg.GetCaCertHash() != th.h.CAHash() {
		t.Fatal("join token response carries the wrong CA pin")
	}
	anon := atellarv1connect.NewHubServiceClient(th.client, th.url)
	reg, err := anon.RegisterManager(ctx, connect.NewRequest(&v1.RegisterManagerRequest{Token: mt.Msg.GetSecret(), CsrPem: csr(t)}))
	if err != nil {
		t.Fatalf("register manager: %v", err)
	}
	if _, err := anon.RegisterManager(ctx, connect.NewRequest(&v1.RegisterManagerRequest{Token: mt.Msg.GetSecret(), CsrPem: csr(t)})); code(err) != connect.CodePermissionDenied {
		t.Fatalf("reusing a single-use token: %v", err)
	}

	mgr := atellarv1connect.NewHubServiceClient(th.client, th.url, th.opts(reg.Msg.GetApiKey()))
	nt, err := tokens.CreateJoinToken(ctx, connect.NewRequest(&v1.CreateJoinTokenRequest{JoinToken: &v1.JoinToken{
		Kind: v1.JoinTokenKind_JOIN_TOKEN_KIND_NODE, Cluster: "eu",
	}}))
	if err != nil {
		t.Fatal(err)
	}
	node, err := mgr.RegisterNode(ctx, connect.NewRequest(&v1.RegisterNodeRequest{Token: nt.Msg.GetSecret(), Name: "n1", CsrPem: csr(t), WireguardPublicKey: "pub"}))
	if err != nil {
		t.Fatal(err)
	}
	claims, err := auth.Verify(reg.Msg.GetClusterKey(), node.Msg.GetApiKey(), th.h.now())
	if err != nil || claims.Name != "n1" || claims.Cluster != "eu" {
		t.Fatalf("node token = %+v, %v", claims, err)
	}
	if node.Msg.GetBackboneIp() != "100.64.0.1" {
		t.Fatalf("backbone ip = %s", node.Msg.GetBackboneIp())
	}
	if _, err := mgr.RegisterNode(ctx, connect.NewRequest(&v1.RegisterNodeRequest{Token: nt.Msg.GetSecret(), Name: "n1", CsrPem: csr(t)})); code(err) != connect.CodeAlreadyExists {
		t.Fatalf("joining a taken name: %v", err)
	}
	if _, err := atellarv1connect.NewNamespaceServiceClient(th.client, th.url, th.opts(node.Msg.GetApiKey())).ListNamespaces(ctx, connect.NewRequest(&v1.ListRequest{})); code(err) != connect.CodeUnauthenticated {
		t.Fatalf("node token at the Hub: %v", err)
	}

	ns, err := atellarv1connect.NewNamespaceServiceClient(th.client, th.url, admin).CreateNamespace(ctx, connect.NewRequest(&v1.CreateNamespaceRequest{Namespace: &v1.Namespace{Meta: &v1.Meta{Name: "web"}}}))
	if err != nil {
		t.Fatal(err)
	}
	b1, err := mgr.AllocateBlock(ctx, connect.NewRequest(&v1.AllocateBlockRequest{NamespaceId: ns.Msg.GetNamespaceId(), Family: 4}))
	if err != nil {
		t.Fatal(err)
	}
	b2, err := mgr.AllocateBlock(ctx, connect.NewRequest(&v1.AllocateBlockRequest{NamespaceId: ns.Msg.GetNamespaceId(), Family: 4}))
	if err != nil || b1.Msg.GetCidr() != "10.128.0.0/26" || b2.Msg.GetCidr() != "10.128.0.64/26" {
		t.Fatalf("blocks = %s, %s (%v)", b1.Msg.GetCidr(), b2.Msg.GetCidr(), err)
	}
	b6, err := mgr.AllocateBlock(ctx, connect.NewRequest(&v1.AllocateBlockRequest{NamespaceId: ns.Msg.GetNamespaceId(), Family: 6}))
	if err != nil || b6.Msg.GetCidr() != "fd00:a7e1:1::/120" {
		t.Fatalf("v6 block = %v, %v", b6, err)
	}
	if _, err := atellarv1connect.NewHubServiceClient(th.client, th.url, admin).AllocateBlock(ctx, connect.NewRequest(&v1.AllocateBlockRequest{NamespaceId: 1, Family: 4})); code(err) != connect.CodePermissionDenied {
		t.Fatalf("admin calling a Manager method: %v", err)
	}
}

func TestSecretsAreSealed(t *testing.T) {
	th := newTestHub(t)
	ctx := context.Background()
	c := atellarv1connect.NewSecretServiceClient(th.client, th.url, th.opts(adminToken))
	if _, err := c.CreateSecret(ctx, connect.NewRequest(&v1.CreateSecretRequest{Secret: &v1.Secret{
		Meta: &v1.Meta{Name: "db", Namespace: auth.SystemNamespace}, Data: map[string][]byte{"password": []byte("hunter2")},
	}})); err != nil {
		t.Fatal(err)
	}
	raw, err := th.store.Get(ctx, store.Secrets, auth.SystemNamespace, "db")
	if err != nil {
		t.Fatal(err)
	}
	if bytes.Contains(raw.(*v1.Secret).GetData()["password"], []byte("hunter2")) {
		t.Fatal("secret is stored in plain text")
	}
	got, err := c.GetSecret(ctx, connect.NewRequest(&v1.GetRequest{Namespace: auth.SystemNamespace, Name: "db"}))
	if err != nil || string(got.Msg.GetData()["password"]) != "hunter2" {
		t.Fatalf("read back = %v, %v", got, err)
	}
}

func TestDeploymentRollback(t *testing.T) {
	th := newTestHub(t)
	ctx := context.Background()
	if _, err := th.store.Create(ctx, store.Clusters, &v1.Cluster{Meta: &v1.Meta{Name: "eu"}, Status: &v1.ClusterStatus{Connected: true}}, ""); err != nil {
		t.Fatal(err)
	}
	c := atellarv1connect.NewDeploymentServiceClient(th.client, th.url, th.opts(adminToken))
	tmpl := func(image string) *v1.Template {
		return &v1.Template{Labels: map[string]string{"app": "web"}, Spec: &v1.ContainerSpec{Image: image}}
	}
	d, err := c.CreateDeployment(ctx, connect.NewRequest(&v1.CreateDeploymentRequest{Deployment: &v1.Deployment{
		Meta: &v1.Meta{Name: "web", Namespace: auth.SystemNamespace}, Template: tmpl("nginx:1"), Replicas: 2,
	}}))
	if err != nil {
		t.Fatal(err)
	}
	if d.Msg.GetStatus().GetCluster() != "eu" || d.Msg.GetMaxSurge() != 1 || len(d.Msg.GetHistory()) != 1 {
		t.Fatalf("created deployment = %v", d.Msg)
	}
	next := d.Msg
	next.Template = tmpl("nginx:2")
	up, err := c.UpdateDeployment(ctx, connect.NewRequest(next))
	if err != nil || up.Msg.GetStatus().GetRevision() != 2 {
		t.Fatalf("update = %v, %v", up, err)
	}
	back, err := c.RollbackDeployment(ctx, connect.NewRequest(&v1.RollbackDeploymentRequest{Namespace: auth.SystemNamespace, Name: "web"}))
	if err != nil {
		t.Fatal(err)
	}
	if back.Msg.GetTemplate().GetSpec().GetImage() != "nginx:1" || back.Msg.GetStatus().GetRevision() != 3 || len(back.Msg.GetHistory()) != 3 {
		t.Fatalf("rollback = %v", back.Msg)
	}
	if _, err := c.RollbackDeployment(ctx, connect.NewRequest(&v1.RollbackDeploymentRequest{Namespace: auth.SystemNamespace, Name: "web", Revision: 42})); code(err) != connect.CodeNotFound {
		t.Fatalf("rollback to a missing revision: %v", err)
	}
}
