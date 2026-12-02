// Package pkitest creates throwaway Atellar PKI for tests.
package pkitest

import (
	"crypto/tls"
	"testing"
	"time"

	"github.com/hasirciogluhq/atellar/internal/pki"
)

// PKI is a fresh CA.
type PKI struct {
	CA *pki.CA
}

func New(t testing.TB) *PKI {
	t.Helper()
	ca, _, err := pki.NewCA(time.Now())
	if err != nil {
		t.Fatalf("pki: %v", err)
	}
	return &PKI{CA: ca}
}

// KeyPair issues a certificate for id with a new key.
func (p *PKI) KeyPair(t testing.TB, id pki.Identity) *pki.KeyPair {
	t.Helper()
	key, keyPEM, err := pki.NewKey()
	if err != nil {
		t.Fatal(err)
	}
	certPEM, err := p.CA.Sign(key.Public(), id, time.Now())
	if err != nil {
		t.Fatal(err)
	}
	kp, err := pki.NewKeyPair(certPEM, keyPEM, p.CA.PEM, nil)
	if err != nil {
		t.Fatal(err)
	}
	return kp
}

// Client trusts the CA and verifies serverName; kp may be nil.
func (p *PKI) Client(t testing.TB, serverName string, kp *pki.KeyPair) *tls.Config {
	t.Helper()
	cfg, err := pki.ClientConfig(p.CA.PEM, serverName, kp)
	if err != nil {
		t.Fatal(err)
	}
	return cfg
}
