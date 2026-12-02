package ingress

import (
	"context"
	"crypto/rand"
	"crypto/x509"
	"encoding/pem"
	"errors"
	"fmt"
	"slices"
	"time"

	"golang.org/x/crypto/acme"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/pki"
)

// ACME runs on one ingress instance per host: the holder of the host's
// lease in the Hub. It keeps renewing the lease while the host needs a
// certificate, through failed orders and their backoff too, so retries are
// paced for all instances together. Another instance takes over only when
// the holder stops renewing.
const (
	// leaseRenew is how often held leases are renewed and other hosts'
	// leases asked for; the Hub keeps a lease for 2 minutes.
	leaseRenew = 20 * time.Second
	// leaseLost is when a holder without a grant stops, well before the Hub
	// hands the lease to someone else.
	leaseLost    = time.Minute
	renewBefore  = 30 * 24 * time.Hour
	orderTimeout = 5 * time.Minute
	// publishTimeout bounds the wait for a challenge to come back through
	// the feed, which means the Hub stored it for every cluster.
	publishTimeout = 30 * time.Second
	minBackoff     = time.Minute
	maxBackoff     = time.Hour
)

// requestLeases asks for the lease of every HTTP host that needs a
// certificate; for held leases this is the renewal.
func (s *server) requestLeases(ctx context.Context) {
	ctx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	t := s.table.Load()
	now := time.Now()
	for host := range t.hosts {
		if !t.needsCert(host, now) {
			continue
		}
		if s.send(ctx, &v1.WorkloadMessage{Msg: &v1.WorkloadMessage_AcquireLease{AcquireLease: host}}) != nil {
			return
		}
	}
}

// granted records a lease grant and starts working on the host.
func (s *server) granted(ctx context.Context, host string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.leaseAt[host] = time.Now()
	if s.owning[host] {
		return
	}
	s.owning[host] = true
	go func() {
		s.own(ctx, host)
		s.mu.Lock()
		delete(s.owning, host)
		s.mu.Unlock()
	}()
}

func (s *server) holds(host string) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return time.Since(s.leaseAt[host]) < leaseLost
}

// own obtains a certificate for host while holding its lease, and sends
// it until it comes back through the feed.
func (s *server) own(ctx context.Context, host string) {
	var issued *v1.Certificate
	backoff := minBackoff
	for attempt := 0; s.holds(host) && s.table.Load().needsCert(host, time.Now()); {
		wait := leaseRenew
		if issued == nil {
			c, err := s.obtain(ctx, host, attempt)
			if err != nil {
				s.log.Warn("ingress: acme order", "host", host, "attempt", attempt, "retry_in", backoff, "err", err)
				attempt++
				wait, backoff = backoff, min(2*backoff, maxBackoff)
			} else {
				s.log.Info("ingress: certificate obtained", "host", host)
				issued = c
			}
		}
		if issued != nil && s.send(ctx, &v1.WorkloadMessage{Msg: &v1.WorkloadMessage_Certificate{Certificate: issued}}) != nil {
			return
		}
		select {
		case <-ctx.Done():
			return
		case <-time.After(wait):
		}
	}
}

// acmeClient returns this process's ACME account. Its key lives only in
// memory (the ingress keeps no state); the account is registered on the
// first order of the process.
func (s *server) acmeClient(ctx context.Context) (*acme.Client, error) {
	s.accountMu.Lock()
	defer s.accountMu.Unlock()
	if s.account != nil {
		return s.account, nil
	}
	key, _, err := pki.NewKey()
	if err != nil {
		return nil, err
	}
	c := &acme.Client{Key: key, DirectoryURL: s.cfg.ACMEDirectory, HTTPClient: s.acme, UserAgent: "atellar-ingress"}
	acct := &acme.Account{}
	if s.cfg.ACMEEmail != "" {
		acct.Contact = []string{"mailto:" + s.cfg.ACMEEmail}
	}
	if _, err := c.Register(ctx, acct, acme.AcceptTOS); err != nil && !errors.Is(err, acme.ErrAccountAlreadyExists) {
		return nil, fmt.Errorf("register acme account: %w", err)
	}
	s.account = c
	return c, nil
}

// obtain runs one ACME order for host. Challenges are published to every
// ingress instance and removed when the order ends.
func (s *server) obtain(ctx context.Context, host string, attempt int) (*v1.Certificate, error) {
	ctx, cancel := context.WithTimeout(ctx, orderTimeout)
	defer cancel()
	client, err := s.acmeClient(ctx)
	if err != nil {
		return nil, err
	}
	order, err := client.AuthorizeOrder(ctx, acme.DomainIDs(host))
	if err != nil {
		return nil, err
	}
	var tokens []string
	defer func() {
		ctx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 10*time.Second)
		defer cancel()
		for _, tok := range tokens {
			_ = s.send(ctx, &v1.WorkloadMessage{Msg: &v1.WorkloadMessage_DeleteAcmeChallenge{DeleteAcmeChallenge: tok}})
		}
	}()
	for _, u := range order.AuthzURLs {
		z, err := client.GetAuthorization(ctx, u)
		if err != nil {
			return nil, err
		}
		if z.Status == acme.StatusValid {
			continue
		}
		chal := pickChallenge(z.Challenges, attempt)
		if chal == nil {
			return nil, fmt.Errorf("no http-01 or tls-alpn-01 challenge offered for %s", host)
		}
		pub, err := challengeOf(client, chal, host)
		if err != nil {
			return nil, err
		}
		if err := s.send(ctx, &v1.WorkloadMessage{Msg: &v1.WorkloadMessage_AcmeChallenge{AcmeChallenge: pub}}); err != nil {
			return nil, err
		}
		tokens = append(tokens, chal.Token)
		if err := s.awaitPublished(ctx, chal.Token); err != nil {
			return nil, err
		}
		if _, err := client.Accept(ctx, chal); err != nil {
			return nil, err
		}
		if _, err := client.WaitAuthorization(ctx, z.URI); err != nil {
			return nil, err
		}
	}
	if order, err = client.WaitOrder(ctx, order.URI); err != nil {
		return nil, err
	}
	key, keyPEM, err := pki.NewKey()
	if err != nil {
		return nil, err
	}
	csr, err := x509.CreateCertificateRequest(rand.Reader, &x509.CertificateRequest{DNSNames: []string{host}}, key)
	if err != nil {
		return nil, err
	}
	chain, _, err := client.CreateCertFromOrder(ctx, order, csr, true)
	if err != nil {
		return nil, err
	}
	var certPEM []byte
	for _, der := range chain {
		certPEM = append(certPEM, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der})...)
	}
	return &v1.Certificate{Host: host, CertPem: string(certPEM), KeyPem: string(keyPEM)}, nil
}

// pickChallenge prefers HTTP-01 and alternates with TLS-ALPN-01 on retries,
// so a host whose port 80 is blocked still gets a certificate.
func pickChallenge(chals []*acme.Challenge, attempt int) *acme.Challenge {
	types := []string{"http-01", "tls-alpn-01"}
	if attempt%2 == 1 {
		slices.Reverse(types)
	}
	for _, typ := range types {
		for _, c := range chals {
			if c.Type == typ {
				return c
			}
		}
	}
	return nil
}

// challengeOf is what every ingress instance needs to answer chal.
func challengeOf(client *acme.Client, chal *acme.Challenge, host string) (*v1.AcmeChallenge, error) {
	ka, err := client.HTTP01ChallengeResponse(chal.Token)
	if err != nil {
		return nil, err
	}
	out := &v1.AcmeChallenge{Token: chal.Token, KeyAuthorization: ka, Host: host}
	if chal.Type == "tls-alpn-01" {
		key, keyPEM, err := pki.NewKey()
		if err != nil {
			return nil, err
		}
		cert, err := client.TLSALPN01ChallengeCert(chal.Token, host, acme.WithKey(key))
		if err != nil {
			return nil, err
		}
		out.CertPem = string(pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: cert.Certificate[0]}))
		out.KeyPem = string(keyPEM)
	}
	return out, nil
}

// awaitPublished waits until the challenge comes back through the feed.
func (s *server) awaitPublished(ctx context.Context, token string) error {
	ctx, cancel := context.WithTimeout(ctx, publishTimeout)
	defer cancel()
	tick := time.NewTicker(100 * time.Millisecond)
	defer tick.Stop()
	for s.table.Load().tokens[token] == "" {
		select {
		case <-ctx.Done():
			return fmt.Errorf("challenge not published: %w", ctx.Err())
		case <-tick.C:
		}
	}
	return nil
}
