// Package client is the Go client of the Atellar Hub API: the generated
// Connect clients of every public service, set up with the Hub's pinned CA
// and an API key. Other languages use the generated stubs from api/ or
// plain JSON over HTTP.
package client

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"net/http"

	"connectrpc.com/connect"
	"golang.org/x/net/http2"

	"github.com/hasirciogluhq/atellar/api/atellar/v1/atellarv1connect"
)

// serverName is the name every Hub certificate carries, independent of
// the address it is reached on.
const serverName = "atellar"

// Client calls one Hub.
type Client struct {
	APIKeys         atellarv1connect.ApiKeyServiceClient
	Audit           atellarv1connect.AuditServiceClient
	Clusters        atellarv1connect.ClusterServiceClient
	Configs         atellarv1connect.ConfigServiceClient
	Containers      atellarv1connect.ContainerServiceClient
	CronJobs        atellarv1connect.CronJobServiceClient
	DaemonSets      atellarv1connect.DaemonSetServiceClient
	Deployments     atellarv1connect.DeploymentServiceClient
	Events          atellarv1connect.EventServiceClient
	Flows           atellarv1connect.FlowServiceClient
	Ingresses       atellarv1connect.IngressServiceClient
	Jobs            atellarv1connect.JobServiceClient
	JoinTokens      atellarv1connect.JoinTokenServiceClient
	Namespaces      atellarv1connect.NamespaceServiceClient
	NetworkPolicies atellarv1connect.NetworkPolicyServiceClient
	Nodes           atellarv1connect.NodeServiceClient
	Paths           atellarv1connect.PathServiceClient
	RoleBindings    atellarv1connect.RoleBindingServiceClient
	Roles           atellarv1connect.RoleServiceClient
	Secrets         atellarv1connect.SecretServiceClient
	Segments        atellarv1connect.SegmentServiceClient
	Services        atellarv1connect.ServiceServiceClient
	Users           atellarv1connect.UserServiceClient
}

// New returns a client of the Hub at addr (host:port) that trusts only
// caPEM and authenticates with apiKey.
func New(addr, apiKey string, caPEM []byte) (*Client, error) {
	pool := x509.NewCertPool()
	if !pool.AppendCertsFromPEM(caPEM) {
		return nil, errors.New("no CA certificate found")
	}
	hc := &http.Client{Transport: &http2.Transport{TLSClientConfig: &tls.Config{
		MinVersion: tls.VersionTLS12, RootCAs: pool, ServerName: serverName, NextProtos: []string{"h2"},
	}}}
	base := "https://" + addr
	opt := connect.WithInterceptors(bearer(apiKey))
	return &Client{
		APIKeys:         atellarv1connect.NewApiKeyServiceClient(hc, base, opt),
		Audit:           atellarv1connect.NewAuditServiceClient(hc, base, opt),
		Clusters:        atellarv1connect.NewClusterServiceClient(hc, base, opt),
		Configs:         atellarv1connect.NewConfigServiceClient(hc, base, opt),
		Containers:      atellarv1connect.NewContainerServiceClient(hc, base, opt),
		CronJobs:        atellarv1connect.NewCronJobServiceClient(hc, base, opt),
		DaemonSets:      atellarv1connect.NewDaemonSetServiceClient(hc, base, opt),
		Deployments:     atellarv1connect.NewDeploymentServiceClient(hc, base, opt),
		Events:          atellarv1connect.NewEventServiceClient(hc, base, opt),
		Flows:           atellarv1connect.NewFlowServiceClient(hc, base, opt),
		Ingresses:       atellarv1connect.NewIngressServiceClient(hc, base, opt),
		Jobs:            atellarv1connect.NewJobServiceClient(hc, base, opt),
		JoinTokens:      atellarv1connect.NewJoinTokenServiceClient(hc, base, opt),
		Namespaces:      atellarv1connect.NewNamespaceServiceClient(hc, base, opt),
		NetworkPolicies: atellarv1connect.NewNetworkPolicyServiceClient(hc, base, opt),
		Nodes:           atellarv1connect.NewNodeServiceClient(hc, base, opt),
		Paths:           atellarv1connect.NewPathServiceClient(hc, base, opt),
		RoleBindings:    atellarv1connect.NewRoleBindingServiceClient(hc, base, opt),
		Roles:           atellarv1connect.NewRoleServiceClient(hc, base, opt),
		Secrets:         atellarv1connect.NewSecretServiceClient(hc, base, opt),
		Segments:        atellarv1connect.NewSegmentServiceClient(hc, base, opt),
		Services:        atellarv1connect.NewServiceServiceClient(hc, base, opt),
		Users:           atellarv1connect.NewUserServiceClient(hc, base, opt),
	}, nil
}

// bearer sets the API key on every unary and streaming call.
type bearer string

func (b bearer) WrapUnary(next connect.UnaryFunc) connect.UnaryFunc {
	return func(ctx context.Context, req connect.AnyRequest) (connect.AnyResponse, error) {
		req.Header().Set("Authorization", "Bearer "+string(b))
		return next(ctx, req)
	}
}

func (b bearer) WrapStreamingClient(next connect.StreamingClientFunc) connect.StreamingClientFunc {
	return func(ctx context.Context, spec connect.Spec) connect.StreamingClientConn {
		conn := next(ctx, spec)
		conn.RequestHeader().Set("Authorization", "Bearer "+string(b))
		return conn
	}
}

func (bearer) WrapStreamingHandler(next connect.StreamingHandlerFunc) connect.StreamingHandlerFunc {
	return next
}
