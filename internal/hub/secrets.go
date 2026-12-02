package hub

import (
	"context"

	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// Secrets are sealed before they reach the store and opened for readers
// with the secrets:read scope (the generic handlers authorize that).
func (h *Hub) secrets() kindAPI[v1.Secret, *v1.Secret, v1.CreateSecretRequest, v1.ListSecretsResponse, v1.SecretEvent] {
	return kindAPI[v1.Secret, *v1.Secret, v1.CreateSecretRequest, v1.ListSecretsResponse, v1.SecretEvent]{
		kind: store.Secrets, service: "SecretService", singular: "Secret", plural: "Secrets",
		fromCreate: func(r *v1.CreateSecretRequest) (*v1.Secret, string) { return r.GetSecret(), r.GetRequestId() },
		list:       func(items []*v1.Secret) *v1.ListSecretsResponse { return &v1.ListSecretsResponse{Items: items} },
		event:      func(t v1.EventType, o *v1.Secret) *v1.SecretEvent { return &v1.SecretEvent{Type: t, Object: o} },
		prepare: func(_ context.Context, s *v1.Secret) error {
			h.crypt.sealSecret(s)
			return nil
		},
		update: func(_ context.Context, _, req *v1.Secret) (*v1.Secret, error) {
			h.crypt.sealSecret(req)
			return req, nil
		},
		view: h.openedSecret,
	}
}

// openedSecret returns a copy with plain values; values that fail to open
// are left out rather than shown sealed.
func (h *Hub) openedSecret(s *v1.Secret) *v1.Secret {
	if s == nil {
		return nil
	}
	out := proto.Clone(s).(*v1.Secret)
	for k, v := range out.Data {
		plain, err := h.crypt.open(v)
		if err != nil {
			h.log.Error("open secret", "namespace", s.GetMeta().GetNamespace(), "name", s.GetMeta().GetName(), "key", k, "err", err)
			delete(out.Data, k)
			continue
		}
		out.Data[k] = plain
	}
	return out
}
