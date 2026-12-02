package hub

import (
	"context"
	"crypto/sha256"
	"crypto/tls"
	"encoding/hex"
	"errors"
	"strings"
	"time"

	"connectrpc.com/connect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// ACME state of the ingress lives in the system namespace, which the feed
// carries to every Manager: a Config "acme-..." per pending challenge and a
// Secret "tls-..." per host certificate. Both hold their host under "host";
// the Manager turns them into the ingress feed by these name prefixes.
//
// Challenge Configs may hold the key of a TLS-ALPN-01 challenge
// certificate. It needs no sealing: the certificate is self-signed, lives
// for one authorization and proves nothing by itself; the CA trusts only
// who answers on the host's address, and its acmeIdentifier is derived from
// the token and the account key's public thumbprint.
const acmeLeaseTTL = 2 * time.Minute

func challengeName(token string) string {
	sum := sha256.Sum256([]byte(token))
	return "acme-" + hex.EncodeToString(sum[:8])
}

// certName is the readable host cut to fit a name, made unique by a hash
// of the full host ("a-b.c" and "a.b-c" read the same).
func certName(host string) string {
	sum := sha256.Sum256([]byte(host))
	s := strings.ReplaceAll(host, ".", "-")
	if len(s) > 46 {
		s = strings.TrimRight(s[:46], "-")
	}
	return "tls-" + s + "-" + hex.EncodeToString(sum[:4])
}

// ingressesOf returns the HTTP Ingresses of host; ACME calls for hosts no
// Ingress uses are refused.
func (h *Hub) ingressesOf(ctx context.Context, host string) ([]*v1.Ingress, error) {
	all, err := store.Table[*v1.Ingress]{S: h.store, Kind: store.Ingresses}.List(ctx, store.ListOptions{
		Fields: map[string]string{"protocol": store.EnumName(v1.IngressProtocol_INGRESS_PROTOCOL_HTTP)},
	})
	if err != nil {
		return nil, storeErr(err)
	}
	var out []*v1.Ingress
	for _, i := range all {
		if i.GetHost() == host {
			out = append(out, i)
		}
	}
	if len(out) == 0 {
		return nil, connect.NewError(connect.CodeFailedPrecondition, errors.New("no HTTP Ingress uses host "+host))
	}
	return out, nil
}

func (s hubService) AcquireAcmeLease(ctx context.Context, req *connect.Request[v1.AcquireAcmeLeaseRequest]) (*connect.Response[v1.AcquireAcmeLeaseResponse], error) {
	h := s.h
	cluster, err := h.manager(ctx)
	if err != nil {
		return nil, err
	}
	if req.Msg.GetNode() == "" {
		return nil, invalid("node is required")
	}
	if _, err := h.ingressesOf(ctx, req.Msg.GetHost()); err != nil {
		return nil, err
	}
	holder := cluster + "/" + req.Msg.GetNode()
	got, err := h.store.AcquireLease(ctx, "acme/"+req.Msg.GetHost(), holder, acmeLeaseTTL)
	if err != nil {
		return nil, storeErr(err)
	}
	return connect.NewResponse(&v1.AcquireAcmeLeaseResponse{Granted: got == holder}), nil
}

func (s hubService) PutAcmeChallenge(ctx context.Context, req *connect.Request[v1.AcmeChallenge]) (*connect.Response[v1.PutAcmeChallengeResponse], error) {
	h := s.h
	if _, err := h.manager(ctx); err != nil {
		return nil, err
	}
	c := req.Msg
	if c.GetToken() == "" || c.GetKeyAuthorization() == "" {
		return nil, invalid("token and key_authorization are required")
	}
	if _, err := h.ingressesOf(ctx, c.GetHost()); err != nil {
		return nil, err
	}
	cfg := &v1.Config{
		Meta: &v1.Meta{Namespace: auth.SystemNamespace, Name: challengeName(c.GetToken())},
		Data: map[string]string{"token": c.GetToken(), "key_authorization": c.GetKeyAuthorization(), "host": c.GetHost()},
	}
	if c.GetCertPem() != "" {
		cfg.Data["cert.pem"], cfg.Data["key.pem"] = c.GetCertPem(), c.GetKeyPem()
	}
	if err := h.ensure(ctx, store.Configs, cfg); err != nil {
		return nil, storeErr(err)
	}
	return connect.NewResponse(&v1.PutAcmeChallengeResponse{}), nil
}

func (s hubService) DeleteAcmeChallenge(ctx context.Context, req *connect.Request[v1.DeleteAcmeChallengeRequest]) (*connect.Response[v1.DeleteAcmeChallengeResponse], error) {
	h := s.h
	if _, err := h.manager(ctx); err != nil {
		return nil, err
	}
	if _, err := h.store.Delete(ctx, store.Configs, auth.SystemNamespace, challengeName(req.Msg.GetToken())); ignoreNotFound(err) != nil {
		return nil, storeErr(err)
	}
	return connect.NewResponse(&v1.DeleteAcmeChallengeResponse{}), nil
}

// PutCertificate stores a host's certificate, marks its Ingresses ready
// and removes challenges an interrupted order of the host left behind.
func (s hubService) PutCertificate(ctx context.Context, req *connect.Request[v1.Certificate]) (*connect.Response[v1.PutCertificateResponse], error) {
	h := s.h
	if _, err := h.manager(ctx); err != nil {
		return nil, err
	}
	c := req.Msg
	ings, err := h.ingressesOf(ctx, c.GetHost())
	if err != nil {
		return nil, err
	}
	pair, err := tls.X509KeyPair([]byte(c.GetCertPem()), []byte(c.GetKeyPem()))
	if err != nil {
		return nil, invalid("certificate: %v", err)
	}
	if err := pair.Leaf.VerifyHostname(c.GetHost()); err != nil {
		return nil, invalid("certificate: %v", err)
	}
	secret := &v1.Secret{
		Meta: &v1.Meta{Namespace: auth.SystemNamespace, Name: certName(c.GetHost())},
		Data: map[string][]byte{"host": []byte(c.GetHost()), "cert.pem": []byte(c.GetCertPem()), "key.pem": []byte(c.GetKeyPem())},
	}
	h.crypt.sealSecret(secret)
	if err := h.ensure(ctx, store.Secrets, secret); err != nil {
		return nil, storeErr(err)
	}
	for _, i := range ings {
		_, err := store.Table[*v1.Ingress]{S: h.store, Kind: store.Ingresses}.Mutate(ctx, i.GetMeta().GetNamespace(), i.GetMeta().GetName(), func(i *v1.Ingress) bool {
			if i.GetStatus().GetCertificateReady() {
				return false
			}
			if i.Status == nil {
				i.Status = &v1.IngressStatus{}
			}
			i.Status.CertificateReady = true
			return true
		})
		if ignoreNotFound(err) != nil {
			return nil, storeErr(err)
		}
	}
	cfgs, err := store.Table[*v1.Config]{S: h.store, Kind: store.Configs}.List(ctx, store.ListOptions{Namespace: auth.SystemNamespace})
	if err != nil {
		return nil, storeErr(err)
	}
	for _, cfg := range cfgs {
		if strings.HasPrefix(cfg.GetMeta().GetName(), "acme-") && cfg.GetData()["host"] == c.GetHost() {
			if _, err := h.store.Delete(ctx, store.Configs, auth.SystemNamespace, cfg.GetMeta().GetName()); ignoreNotFound(err) != nil {
				return nil, storeErr(err)
			}
		}
	}
	return connect.NewResponse(&v1.PutCertificateResponse{}), nil
}

// setCertificateReady marks an HTTP Ingress whose host already has a
// certificate, such as a second path on the same host.
func (h *Hub) setCertificateReady(ctx context.Context, i *v1.Ingress) error {
	if i.GetProtocol() != v1.IngressProtocol_INGRESS_PROTOCOL_HTTP {
		return nil
	}
	_, err := h.store.Get(ctx, store.Secrets, auth.SystemNamespace, certName(i.GetHost()))
	if err != nil && !isNotFound(err) {
		return storeErr(err)
	}
	if i.Status == nil {
		i.Status = &v1.IngressStatus{}
	}
	i.Status.CertificateReady = err == nil
	return nil
}
