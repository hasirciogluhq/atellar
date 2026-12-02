package agent

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"

	"connectrpc.com/connect"
	"golang.zx2c4.com/wireguard/wgctrl/wgtypes"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/api/atellar/v1/atellarv1connect"
	"github.com/hasirciogluhq/atellar/internal/pki"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

// Credentials are what `atellar agent join` gets through the Manager. The
// agent rewrites the file when it renews them.
type Credentials struct {
	// Managers are the host:port addresses of the cluster's Manager replicas.
	Managers   []string `json:"managers"`
	Cluster    string   `json:"cluster"`
	Node       string   `json:"node"`
	BackboneIP string   `json:"backbone_ip"`
	APIKey     string   `json:"api_key"`
	CAPEM      string   `json:"ca_pem"`
	CertPEM    string   `json:"cert_pem"`
	KeyPEM     string   `json:"key_pem"`
	// WireGuardKey is the node's WireGuard private key (base64).
	WireGuardKey string `json:"wireguard_key"`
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
	if len(c.Managers) == 0 || c.Node == "" || c.APIKey == "" || c.WireGuardKey == "" {
		return nil, errors.New("credentials are incomplete; run `atellar agent join` again")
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

// Join registers this node through a Manager using a node join token; the
// Manager is trusted through the CA hash printed with the token. A standby
// replica names the leader, which is asked instead.
func Join(ctx context.Context, managers []string, token, caHash, name string, labels map[string]string) (*Credentials, error) {
	if len(managers) == 0 {
		return nil, errors.New("no Manager address")
	}
	caPEM, err := pki.FetchCA(ctx, managers[0], caHash)
	if err != nil {
		return nil, err
	}
	wg, err := wgtypes.GeneratePrivateKey()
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
	client, err := pki.HTTPClient(caPEM)
	if err != nil {
		return nil, err
	}
	req := &v1.RegisterNodeRequest{Token: token, Name: name, Labels: labels, WireguardPublicKey: wg.PublicKey().String(), CsrPem: string(csr)}
	res, err := atellarv1connect.NewManagerServiceClient(client, "https://"+managers[0]).RegisterNode(ctx, connect.NewRequest(req))
	if leader := stream.Leader(err); leader != "" {
		res, err = atellarv1connect.NewManagerServiceClient(client, "https://"+leader).RegisterNode(ctx, connect.NewRequest(req))
	}
	if err != nil {
		return nil, err
	}
	m := res.Msg
	return &Credentials{
		Managers: managers, Cluster: m.GetCluster(), Node: m.GetNode(), BackboneIP: m.GetBackboneIp(),
		APIKey: m.GetApiKey(), CAPEM: m.GetCaPem(), CertPEM: m.GetCertPem(), KeyPEM: string(keyPEM),
		WireGuardKey: wg.String(),
	}, nil
}
