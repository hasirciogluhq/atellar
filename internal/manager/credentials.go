package manager

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"os"
	"path/filepath"

	"connectrpc.com/connect"
	"golang.org/x/net/http2"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/api/atellar/v1/atellarv1connect"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/pki"
)

// Credentials are what `atellar manager join` gets from the Hub. They are
// the Manager's configuration, not state: every replica of a cluster may
// use a copy, and the Manager rewrites its file when it renews them.
type Credentials struct {
	Hub     string `json:"hub"` // host:port
	Cluster string `json:"cluster"`
	APIKey  string `json:"api_key"`
	CAPEM   string `json:"ca_pem"`
	CertPEM string `json:"cert_pem"`
	KeyPEM  string `json:"key_pem"`
	// ClusterKey signs and verifies node and workload tokens offline.
	ClusterKey []byte `json:"cluster_key"`
}

func LoadCredentials(path string) (*Credentials, error) {
	b, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	c := &Credentials{}
	if err := json.Unmarshal(b, c); err != nil {
		return nil, err
	}
	if c.Hub == "" || c.Cluster == "" || c.APIKey == "" || len(c.ClusterKey) == 0 {
		return nil, errors.New("credentials are incomplete; run `atellar manager join` again")
	}
	return c, nil
}

// Save writes the file atomically, readable by its owner only.
func (c *Credentials) Save(path string) error {
	b, err := json.MarshalIndent(c, "", "  ")
	if err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return err
	}
	tmp := path + ".tmp"
	if err := os.WriteFile(tmp, b, 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, path)
}

// Join registers this Manager with the Hub using a manager join token; the
// Hub is trusted through the CA hash printed with the token.
func Join(ctx context.Context, hub, token, caHash string) (*Credentials, error) {
	caPEM, err := pki.FetchCA(ctx, hub, caHash)
	if err != nil {
		return nil, err
	}
	key, keyPEM, err := pki.NewKey()
	if err != nil {
		return nil, err
	}
	csr, err := pki.NewCSR(key)
	if err != nil {
		return nil, err
	}
	client, err := httpClient(caPEM, nil)
	if err != nil {
		return nil, err
	}
	res, err := atellarv1connect.NewHubServiceClient(client, "https://"+hub).RegisterManager(ctx,
		connect.NewRequest(&v1.RegisterManagerRequest{Token: token, CsrPem: string(csr)}))
	if err != nil {
		return nil, err
	}
	m := res.Msg
	return &Credentials{
		Hub: hub, Cluster: m.GetCluster(), APIKey: m.GetApiKey(), CAPEM: m.GetCaPem(),
		CertPEM: m.GetCertPem(), KeyPEM: string(keyPEM), ClusterKey: m.GetClusterKey(),
	}, nil
}

// httpClient speaks HTTP/2 over TLS to a server with an Atellar certificate.
func httpClient(caPEM []byte, kp *pki.KeyPair) (*http.Client, error) {
	cfg, err := pki.ClientConfig(caPEM, pki.ServerName, kp)
	if err != nil {
		return nil, err
	}
	return &http.Client{Transport: &http2.Transport{TLSClientConfig: cfg}}, nil
}

// hubClient calls the Hub as this Manager.
func (c *Credentials) hubClient(apiKey func() string) (*http.Client, connect.ClientOption, error) {
	client, err := httpClient([]byte(c.CAPEM), nil)
	if err != nil {
		return nil, nil, err
	}
	return client, connect.WithInterceptors(auth.Bearer(apiKey)), nil
}
