// Package pki holds the Atellar CA and the certificates it issues. The Hub
// owns the only CA. Hub and Manager servers present certificates for
// ServerName; nodes get server+client certificates for their backbone IP
// (origin tunnels), the ingress workload gets client certificates. The
// identity of every certificate is its URI SAN atellar://<kind>/<cluster>/<name>.
//
// Clients that do not have the CA yet fetch it once and check it against a
// pinned hash (sha256 of the CA public key), the way kubeadm's
// --discovery-token-ca-cert-hash works.
package pki

import (
	"context"
	"crypto"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/sha256"
	"crypto/subtle"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/hex"
	"encoding/pem"
	"errors"
	"fmt"
	"math/big"
	"net"
	"net/http"
	"net/url"
	"strings"
	"sync"
	"time"

	"golang.org/x/net/http2"
)

// ServerName is the DNS name every Hub and Manager certificate carries and
// every client verifies, so certificates do not depend on the dialed address.
const ServerName = "atellar"

// Identity kinds.
const (
	KindHub      = "hub"
	KindManager  = "manager"
	KindNode     = "node"
	KindWorkload = "workload"
)

const (
	caValidity   = 10 * 365 * 24 * time.Hour
	certValidity = 90 * 24 * time.Hour
	// renewBefore reissues certificates this long before expiry.
	renewBefore = 30 * 24 * time.Hour
	hashPrefix  = "sha256:"
)

// CA is a certificate authority with its private key.
type CA struct {
	Cert *x509.Certificate
	Key  crypto.Signer
	PEM  []byte
}

// NewCA creates a self-signed CA and returns it with its key as PEM.
func NewCA(now time.Time) (*CA, []byte, error) {
	key, keyPEM, err := NewKey()
	if err != nil {
		return nil, nil, err
	}
	tmpl := &x509.Certificate{
		SerialNumber:          serial(),
		Subject:               pkix.Name{CommonName: "atellar-ca"},
		NotBefore:             now.Add(-time.Hour),
		NotAfter:              now.Add(caValidity),
		KeyUsage:              x509.KeyUsageCertSign | x509.KeyUsageCRLSign | x509.KeyUsageDigitalSignature,
		BasicConstraintsValid: true,
		IsCA:                  true,
	}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, key.Public(), key)
	if err != nil {
		return nil, nil, err
	}
	cert, err := x509.ParseCertificate(der)
	if err != nil {
		return nil, nil, err
	}
	return &CA{Cert: cert, Key: key, PEM: encodeCert(der)}, keyPEM, nil
}

// ParseCA loads a CA from PEM.
func ParseCA(certPEM, keyPEM []byte) (*CA, error) {
	cert, err := parseCert(certPEM)
	if err != nil {
		return nil, err
	}
	key, err := ParseKey(keyPEM)
	if err != nil {
		return nil, fmt.Errorf("ca key: %w", err)
	}
	return &CA{Cert: cert, Key: key, PEM: encodeCert(cert.Raw)}, nil
}

// Identity is who a certificate belongs to.
type Identity struct {
	Kind    string
	Cluster string
	Name    string
	// Extra SANs: DNS names and IP addresses.
	SANs []string
}

func (id Identity) uri() *url.URL {
	return &url.URL{Scheme: "atellar", Host: id.Kind, Path: "/" + id.Cluster + "/" + id.Name}
}

// Sign issues a certificate for pub. Hub and Manager certificates are server
// certificates for ServerName; node certificates serve and authenticate;
// workload certificates only authenticate.
func (ca *CA) Sign(pub crypto.PublicKey, id Identity, now time.Time) ([]byte, error) {
	tmpl := &x509.Certificate{
		SerialNumber: serial(),
		Subject:      pkix.Name{CommonName: id.Name, Organization: []string{id.Cluster}},
		NotBefore:    now.Add(-time.Hour),
		NotAfter:     now.Add(certValidity),
		KeyUsage:     x509.KeyUsageDigitalSignature,
		URIs:         []*url.URL{id.uri()},
	}
	switch id.Kind {
	case KindHub, KindManager:
		tmpl.ExtKeyUsage = []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth}
		tmpl.DNSNames = []string{ServerName}
	case KindNode:
		tmpl.ExtKeyUsage = []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth, x509.ExtKeyUsageClientAuth}
	case KindWorkload:
		tmpl.ExtKeyUsage = []x509.ExtKeyUsage{x509.ExtKeyUsageClientAuth}
	default:
		return nil, fmt.Errorf("unknown identity kind %q", id.Kind)
	}
	for _, san := range id.SANs {
		if ip := net.ParseIP(strings.TrimSpace(san)); ip != nil {
			tmpl.IPAddresses = append(tmpl.IPAddresses, ip)
		} else if san = strings.TrimSpace(san); san != "" {
			tmpl.DNSNames = append(tmpl.DNSNames, san)
		}
	}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, ca.Cert, pub, ca.Key)
	if err != nil {
		return nil, err
	}
	return encodeCert(der), nil
}

// IdentityOf reads the identity of a certificate issued by Sign.
func IdentityOf(cert *x509.Certificate) (Identity, error) {
	for _, u := range cert.URIs {
		if u.Scheme != "atellar" {
			continue
		}
		cluster, name, ok := strings.Cut(strings.TrimPrefix(u.Path, "/"), "/")
		if ok {
			return Identity{Kind: u.Host, Cluster: cluster, Name: name}, nil
		}
	}
	return Identity{}, errors.New("certificate has no atellar identity")
}

// NewKey returns a P-256 key and its PEM.
func NewKey() (crypto.Signer, []byte, error) {
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		return nil, nil, err
	}
	der, err := x509.MarshalPKCS8PrivateKey(key)
	if err != nil {
		return nil, nil, err
	}
	return key, pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: der}), nil
}

func ParseKey(keyPEM []byte) (crypto.Signer, error) {
	block, _ := pem.Decode(keyPEM)
	if block == nil {
		return nil, errors.New("no PEM key found")
	}
	key, err := x509.ParsePKCS8PrivateKey(block.Bytes)
	if err != nil {
		return nil, err
	}
	signer, ok := key.(crypto.Signer)
	if !ok {
		return nil, errors.New("key cannot sign")
	}
	return signer, nil
}

// NewCSR returns a CSR for key as PEM. The CA ignores its subject and signs
// the identity it knows the requester by.
func NewCSR(key crypto.Signer) ([]byte, error) {
	der, err := x509.CreateCertificateRequest(rand.Reader, &x509.CertificateRequest{}, key)
	if err != nil {
		return nil, err
	}
	return pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE REQUEST", Bytes: der}), nil
}

// ParseCSR checks a CSR's signature and returns its public key.
func ParseCSR(csrPEM []byte) (crypto.PublicKey, error) {
	block, _ := pem.Decode(csrPEM)
	if block == nil || block.Type != "CERTIFICATE REQUEST" {
		return nil, errors.New("no PEM certificate request found")
	}
	csr, err := x509.ParseCertificateRequest(block.Bytes)
	if err != nil {
		return nil, err
	}
	if err := csr.CheckSignature(); err != nil {
		return nil, err
	}
	return csr.PublicKey, nil
}

// KeyPair is a renewable certificate: GetCertificate serves the current one
// and asks Renew for a new one when it gets close to expiry.
type KeyPair struct {
	// Renew returns a new certificate and key PEM.
	Renew func() (certPEM, keyPEM []byte, err error)

	mu   sync.Mutex
	cert *tls.Certificate
}

// NewKeyPair starts with the given certificate and key.
func NewKeyPair(certPEM, keyPEM, caPEM []byte, renew func() ([]byte, []byte, error)) (*KeyPair, error) {
	kp := &KeyPair{Renew: renew}
	return kp, kp.Set(certPEM, keyPEM, caPEM)
}

// Set replaces the certificate, e.g. after a renewal the holder started.
func (kp *KeyPair) Set(certPEM, keyPEM, caPEM []byte) error {
	// Serve the CA after the leaf so a client that only has a pin can check it.
	cert, err := tls.X509KeyPair(append(append([]byte{}, certPEM...), caPEM...), keyPEM)
	if err != nil {
		return err
	}
	kp.mu.Lock()
	kp.cert = &cert
	kp.mu.Unlock()
	return nil
}

// Current returns the certificate, renewing it first when due. A failed
// renewal keeps serving the old certificate; it is still valid for weeks.
func (kp *KeyPair) Current() *tls.Certificate {
	kp.mu.Lock()
	cert := kp.cert
	kp.mu.Unlock()
	if kp.Renew == nil || time.Until(cert.Leaf.NotAfter) > renewBefore {
		return cert
	}
	if certPEM, keyPEM, err := kp.Renew(); err == nil {
		caPEM := []byte{}
		if len(cert.Certificate) > 1 {
			caPEM = encodeCert(cert.Certificate[len(cert.Certificate)-1])
		}
		if kp.Set(certPEM, keyPEM, caPEM) == nil {
			return kp.Current()
		}
	}
	return cert
}

// ServerConfig serves kp. clientCAs, when set, requests and verifies client
// certificates (mTLS); callers then read the identity with IdentityOf.
func ServerConfig(kp *KeyPair, clientCAs []byte) *tls.Config {
	cfg := &tls.Config{
		MinVersion:     tls.VersionTLS12,
		NextProtos:     []string{"h2", "http/1.1"},
		GetCertificate: func(*tls.ClientHelloInfo) (*tls.Certificate, error) { return kp.Current(), nil },
	}
	if clientCAs != nil {
		pool := x509.NewCertPool()
		pool.AppendCertsFromPEM(clientCAs)
		cfg.ClientCAs = pool
		cfg.ClientAuth = tls.RequireAndVerifyClientCert
	}
	return cfg
}

// ClientConfig trusts only the Atellar CA and verifies serverName (ServerName
// for Hub and Manager, the backbone IP for nodes). A non-nil kp is presented
// as client certificate.
func ClientConfig(caPEM []byte, serverName string, kp *KeyPair) (*tls.Config, error) {
	pool := x509.NewCertPool()
	if !pool.AppendCertsFromPEM(caPEM) {
		return nil, errors.New("no CA certificate found")
	}
	cfg := &tls.Config{MinVersion: tls.VersionTLS12, RootCAs: pool, ServerName: serverName, NextProtos: []string{"h2"}}
	if kp != nil {
		cfg.GetClientCertificate = func(*tls.CertificateRequestInfo) (*tls.Certificate, error) { return kp.Current(), nil }
	}
	return cfg, nil
}

// HTTPClient speaks HTTP/2 over TLS to a Hub or Manager (ServerName).
func HTTPClient(caPEM []byte) (*http.Client, error) {
	cfg, err := ClientConfig(caPEM, ServerName, nil)
	if err != nil {
		return nil, err
	}
	return &http.Client{Transport: &http2.Transport{TLSClientConfig: cfg}}, nil
}

// Hash returns the pin of a CA certificate: "sha256:" and the hex SHA-256 of
// its DER encoded public key.
func Hash(cert *x509.Certificate) string {
	sum := sha256.Sum256(cert.RawSubjectPublicKeyInfo)
	return hashPrefix + hex.EncodeToString(sum[:])
}

// HashPEM returns the pin of the first certificate in a PEM bundle.
func HashPEM(caPEM []byte) (string, error) {
	cert, err := parseCert(caPEM)
	if err != nil {
		return "", err
	}
	return Hash(cert), nil
}

// ValidateHash checks the format of a pin.
func ValidateHash(h string) error {
	hexPart, ok := strings.CutPrefix(h, hashPrefix)
	if !ok {
		return fmt.Errorf("CA hash must start with %q", hashPrefix)
	}
	if b, err := hex.DecodeString(hexPart); err != nil || len(b) != sha256.Size {
		return errors.New("CA hash must be sha256: followed by 64 hex characters")
	}
	return nil
}

// FetchCA connects to addr ("host:port"), finds the CA in the chain the
// server presents, checks it against the pin and that it signed the server
// certificate for ServerName, and returns it as PEM. This is the only
// connection made without a trusted CA, and the pin makes it safe.
func FetchCA(ctx context.Context, addr, pin string) ([]byte, error) {
	if err := ValidateHash(pin); err != nil {
		return nil, err
	}
	var caPEM []byte
	cfg := &tls.Config{
		MinVersion: tls.VersionTLS12,
		ServerName: ServerName,
		// The chain is verified below against the pinned CA instead of the
		// system roots.
		InsecureSkipVerify: true,
		VerifyConnection: func(cs tls.ConnectionState) error {
			ca, err := verifyPinned(cs.PeerCertificates, pin)
			if err != nil {
				return err
			}
			caPEM = encodeCert(ca.Raw)
			return nil
		},
	}
	dialer := &tls.Dialer{NetDialer: &net.Dialer{Timeout: 10 * time.Second}, Config: cfg}
	conn, err := dialer.DialContext(ctx, "tcp", addr)
	if err != nil {
		return nil, fmt.Errorf("fetch CA from %s: %w", addr, err)
	}
	_ = conn.Close()
	return caPEM, nil
}

func verifyPinned(chain []*x509.Certificate, pin string) (*x509.Certificate, error) {
	if len(chain) == 0 {
		return nil, errors.New("server sent no certificate")
	}
	for _, c := range chain[1:] {
		if !c.IsCA || subtle.ConstantTimeCompare([]byte(Hash(c)), []byte(pin)) != 1 {
			continue
		}
		roots := x509.NewCertPool()
		roots.AddCert(c)
		if _, err := chain[0].Verify(x509.VerifyOptions{Roots: roots, DNSName: ServerName}); err != nil {
			return nil, fmt.Errorf("server certificate is not signed by the pinned CA: %w", err)
		}
		return c, nil
	}
	return nil, errors.New("server CA does not match the pinned hash")
}

func parseCert(certPEM []byte) (*x509.Certificate, error) {
	block, _ := pem.Decode(certPEM)
	if block == nil || block.Type != "CERTIFICATE" {
		return nil, errors.New("no PEM certificate found")
	}
	return x509.ParseCertificate(block.Bytes)
}

func encodeCert(der []byte) []byte {
	return pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der})
}

func serial() *big.Int {
	n, err := rand.Int(rand.Reader, new(big.Int).Lsh(big.NewInt(1), 127))
	if err != nil {
		panic(err)
	}
	return n
}
