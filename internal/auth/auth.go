// Package auth holds identities, secrets and authorization.
//
// Users, automations and Managers authenticate with random API keys whose
// SHA-256 hash is stored in the Hub. Nodes and system workloads use signed
// tokens (HMAC with their cluster key): the Hub records node token hashes in
// api_keys for listing and revocation, while the Manager verifies both kinds
// with the cluster key alone, so a Manager restarted while the Hub is down
// still admits its agents and workloads.
package auth

import (
	"context"
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"crypto/subtle"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"strings"
	"time"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

// KeyTTL is the lifetime of every API key and token; holders renew at 2/3.
const KeyTTL = 30 * 24 * time.Hour

// ErrInvalid means the credential is unknown, malformed, expired or revoked.
var ErrInvalid = errors.New("invalid credential")

// Principal is an authenticated caller.
type Principal struct {
	Type v1.SubjectType
	// User or automation name, cluster name (Manager), node name, or workload name.
	Name string
	// Cluster of a Manager, node or workload.
	Cluster string
	// Fixed scopes of admin, Manager, node and workload principals; users and
	// automations get theirs from role bindings.
	Scopes []string
	// Hash of the API key used, for self-renewal.
	KeyHash string
	// Expiry of the credential used.
	Expires time.Time
}

type ctxKey struct{}

func WithPrincipal(ctx context.Context, p *Principal) context.Context {
	return context.WithValue(ctx, ctxKey{}, p)
}

// From returns the caller, nil for unauthenticated procedures.
func From(ctx context.Context) *Principal {
	p, _ := ctx.Value(ctxKey{}).(*Principal)
	return p
}

// NewSecret returns a random 256-bit secret as hex.
func NewSecret() string {
	b := make([]byte, 32)
	_, _ = rand.Read(b)
	return hex.EncodeToString(b)
}

// Hash is the stored form of a secret.
func Hash(secret string) string {
	sum := sha256.Sum256([]byte(secret))
	return hex.EncodeToString(sum[:])
}

// Equal compares secrets in constant time.
func Equal(a, b string) bool { return subtle.ConstantTimeCompare([]byte(a), []byte(b)) == 1 }

// Claims are the contents of a signed token.
type Claims struct {
	Type    v1.SubjectType `json:"t"`
	Name    string         `json:"n"`
	Cluster string         `json:"c"`
	Expires int64          `json:"e"`
	Nonce   string         `json:"r,omitempty"`
}

const tokenPrefix = "atl."

// Sign returns a token "atl.<payload>.<mac>" valid for KeyTTL.
func Sign(key []byte, typ v1.SubjectType, name, cluster string, now time.Time) string {
	return sign(key, Claims{Type: typ, Name: name, Cluster: cluster, Expires: now.Add(KeyTTL).Unix(), Nonce: NewSecret()[:16]})
}

// WorkloadPeriod is how long a workload token stays the same; it is valid
// for two periods, so the current one is always valid for at least one.
const WorkloadPeriod = 90 * 24 * time.Hour

// WorkloadToken returns the token of a system workload. It is the same
// during a whole period, so the Manager can put it into container specs
// without changing them (and recreating the containers) on every restart.
func WorkloadToken(key []byte, name, cluster string, now time.Time) string {
	expires := now.Truncate(WorkloadPeriod).Add(2 * WorkloadPeriod)
	return sign(key, Claims{Type: v1.SubjectType_SUBJECT_TYPE_WORKLOAD, Name: name, Cluster: cluster, Expires: expires.Unix()})
}

func sign(key []byte, c Claims) string {
	payload, _ := json.Marshal(c)
	p := base64.RawURLEncoding.EncodeToString(payload)
	return tokenPrefix + p + "." + base64.RawURLEncoding.EncodeToString(mac(key, p))
}

// Verify checks a token's signature and expiry.
func Verify(key []byte, token string, now time.Time) (*Claims, error) {
	rest, ok := strings.CutPrefix(token, tokenPrefix)
	if !ok {
		return nil, ErrInvalid
	}
	p, sig, ok := strings.Cut(rest, ".")
	if !ok {
		return nil, ErrInvalid
	}
	got, err := base64.RawURLEncoding.DecodeString(sig)
	if err != nil || !hmac.Equal(got, mac(key, p)) {
		return nil, ErrInvalid
	}
	payload, err := base64.RawURLEncoding.DecodeString(p)
	if err != nil {
		return nil, ErrInvalid
	}
	var c Claims
	if json.Unmarshal(payload, &c) != nil || now.Unix() >= c.Expires {
		return nil, ErrInvalid
	}
	return &c, nil
}

// IsSigned reports whether a credential is a signed token rather than a random key.
func IsSigned(token string) bool { return strings.HasPrefix(token, tokenPrefix) }

func mac(key []byte, payload string) []byte {
	h := hmac.New(sha256.New, key)
	h.Write([]byte(payload))
	return h.Sum(nil)
}

// ShouldRenew reports whether a credential is past 2/3 of its lifetime.
func ShouldRenew(expires, now time.Time) bool { return expires.Sub(now) < KeyTTL/3 }
