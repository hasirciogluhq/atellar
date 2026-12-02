package pki

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"encoding/pem"
	"strings"
	"testing"
	"time"
)

func newCA(t *testing.T) *CA {
	t.Helper()
	ca, keyPEM, err := NewCA(time.Now())
	if err != nil {
		t.Fatal(err)
	}
	parsed, err := ParseCA(ca.PEM, keyPEM)
	if err != nil || Hash(parsed.Cert) != Hash(ca.Cert) {
		t.Fatalf("ParseCA round trip: %v", err)
	}
	return ca
}

func issue(t *testing.T, ca *CA, id Identity, now time.Time) *KeyPair {
	t.Helper()
	key, keyPEM, err := NewKey()
	if err != nil {
		t.Fatal(err)
	}
	csr, err := NewCSR(key)
	if err != nil {
		t.Fatal(err)
	}
	pub, err := ParseCSR(csr)
	if err != nil {
		t.Fatal(err)
	}
	certPEM, err := ca.Sign(pub, id, now)
	if err != nil {
		t.Fatal(err)
	}
	kp, err := NewKeyPair(certPEM, keyPEM, ca.PEM, nil)
	if err != nil {
		t.Fatal(err)
	}
	return kp
}

func TestSignIdentities(t *testing.T) {
	ca := newCA(t)
	roots := x509.NewCertPool()
	roots.AddCert(ca.Cert)
	tests := []struct {
		id      Identity
		name    string
		usage   x509.ExtKeyUsage
		wantErr bool
	}{
		{Identity{Kind: KindHub, Name: "hub"}, ServerName, x509.ExtKeyUsageServerAuth, false},
		{Identity{Kind: KindManager, Cluster: "eu", Name: "manager", SANs: []string{"10.0.0.1"}}, ServerName, x509.ExtKeyUsageServerAuth, false},
		{Identity{Kind: KindNode, Cluster: "eu", Name: "n1", SANs: []string{"100.64.0.7"}}, "100.64.0.7", x509.ExtKeyUsageServerAuth, false},
		{Identity{Kind: KindNode, Cluster: "eu", Name: "n1", SANs: []string{"100.64.0.7"}}, "100.64.0.7", x509.ExtKeyUsageClientAuth, false},
		{Identity{Kind: KindWorkload, Cluster: "eu", Name: "ingress"}, "", x509.ExtKeyUsageClientAuth, false},
		{Identity{Kind: KindWorkload, Cluster: "eu", Name: "ingress"}, "", x509.ExtKeyUsageServerAuth, true},
	}
	for _, tt := range tests {
		t.Run(tt.id.Kind+"/"+tt.name, func(t *testing.T) {
			leaf := issue(t, ca, tt.id, time.Now()).Current().Leaf
			_, err := leaf.Verify(x509.VerifyOptions{Roots: roots, DNSName: tt.name, KeyUsages: []x509.ExtKeyUsage{tt.usage}})
			if (err != nil) != tt.wantErr {
				t.Fatalf("Verify err = %v, wantErr %v", err, tt.wantErr)
			}
			got, err := IdentityOf(leaf)
			if err != nil || got.Kind != tt.id.Kind || got.Cluster != tt.id.Cluster || got.Name != tt.id.Name {
				t.Fatalf("IdentityOf = %+v, %v", got, err)
			}
		})
	}
	if _, err := ca.Sign(ca.Cert.PublicKey, Identity{Kind: "bogus"}, time.Now()); err == nil {
		t.Fatal("unknown kind was signed")
	}
}

func TestParseCSRRejectsGarbage(t *testing.T) {
	if _, err := ParseCSR([]byte("nope")); err == nil {
		t.Fatal("garbage CSR accepted")
	}
}

func TestKeyPairRenews(t *testing.T) {
	ca := newCA(t)
	old := issue(t, ca, Identity{Kind: KindHub, Name: "hub"}, time.Now().Add(-80*24*time.Hour))
	fresh := issue(t, ca, Identity{Kind: KindHub, Name: "hub"}, time.Now())
	calls := 0
	old.Renew = func() ([]byte, []byte, error) {
		calls++
		return pemOf(fresh, 0), keyPEMOf(t, fresh), nil
	}
	if got := old.Current().Leaf; !got.Equal(fresh.Current().Leaf) || calls != 1 {
		t.Fatalf("renewal did not happen (calls=%d)", calls)
	}
	if len(old.Current().Certificate) != 2 {
		t.Fatal("renewed chain lost the CA")
	}
}

func TestMutualTLSAndFetchCA(t *testing.T) {
	ca := newCA(t)
	server := issue(t, ca, Identity{Kind: KindManager, Cluster: "eu", Name: "manager"}, time.Now())
	client := issue(t, ca, Identity{Kind: KindNode, Cluster: "eu", Name: "n1"}, time.Now())

	ln, err := tls.Listen("tcp", "127.0.0.1:0", ServerConfig(server, ca.PEM))
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	peers := make(chan Identity, 4)
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			tc := c.(*tls.Conn)
			if tc.Handshake() == nil && len(tc.ConnectionState().PeerCertificates) > 0 {
				id, _ := IdentityOf(tc.ConnectionState().PeerCertificates[0])
				peers <- id
			}
			c.Close()
		}
	}()

	cfg, err := ClientConfig(ca.PEM, ServerName, client)
	if err != nil {
		t.Fatal(err)
	}
	conn, err := tls.Dial("tcp", ln.Addr().String(), cfg)
	if err != nil {
		t.Fatal(err)
	}
	conn.Close()
	if id := <-peers; id.Name != "n1" || id.Kind != KindNode {
		t.Fatalf("server saw %+v", id)
	}

}

func TestFetchCA(t *testing.T) {
	ca := newCA(t)
	server := issue(t, ca, Identity{Kind: KindHub, Name: "hub"}, time.Now())
	ln, err := tls.Listen("tcp", "127.0.0.1:0", ServerConfig(server, nil))
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			_ = c.(*tls.Conn).Handshake()
			c.Close()
		}
	}()
	got, err := FetchCA(context.Background(), ln.Addr().String(), Hash(ca.Cert))
	if err != nil || string(got) != string(ca.PEM) {
		t.Fatalf("FetchCA = %v", err)
	}
	if _, err := FetchCA(context.Background(), ln.Addr().String(), Hash(newCA(t).Cert)); err == nil {
		t.Fatal("FetchCA accepted a wrong pin")
	}
}

func TestValidateHash(t *testing.T) {
	for h, ok := range map[string]bool{
		"sha256:" + strings.Repeat("a", 64): true,
		"sha256:" + strings.Repeat("a", 63): false,
		strings.Repeat("a", 64):             false,
		"sha256:" + strings.Repeat("z", 64): false,
	} {
		if err := ValidateHash(h); (err == nil) != ok {
			t.Errorf("ValidateHash(%q) = %v", h, err)
		}
	}
}

func pemOf(kp *KeyPair, i int) []byte { return encodeCert(kp.Current().Certificate[i]) }

func keyPEMOf(t *testing.T, kp *KeyPair) []byte {
	t.Helper()
	der, err := x509.MarshalPKCS8PrivateKey(kp.Current().PrivateKey)
	if err != nil {
		t.Fatal(err)
	}
	return pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: der})
}
