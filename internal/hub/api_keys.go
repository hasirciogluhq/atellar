package hub

import (
	"context"
	"errors"
	"net/http"

	"connectrpc.com/connect"
	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// API keys are named by the hash of their secret, so authentication is one
// Get. Create, WhoAmI and RenewApiKey are served by mountApiKeys.
func (h *Hub) apiKeys() kindAPI[v1.ApiKey, *v1.ApiKey, struct{}, v1.ListApiKeysResponse, v1.ApiKeyEvent] {
	return kindAPI[v1.ApiKey, *v1.ApiKey, struct{}, v1.ListApiKeysResponse, v1.ApiKeyEvent]{
		kind: store.ApiKeys, service: "ApiKeyService", singular: "ApiKey", plural: "ApiKeys",
		list:  func(items []*v1.ApiKey) *v1.ListApiKeysResponse { return &v1.ListApiKeysResponse{Items: items} },
		event: func(t v1.EventType, o *v1.ApiKey) *v1.ApiKeyEvent { return &v1.ApiKeyEvent{Type: t, Object: o} },
		update: func(_ context.Context, old, req *v1.ApiKey) (*v1.ApiKey, error) {
			req.SubjectType, req.Subject, req.ExpireTime = old.SubjectType, old.Subject, old.ExpireTime
			return req, nil
		},
	}
}

// issueKey stores a new random key for a subject and returns it with its secret.
func (h *Hub) issueKey(ctx context.Context, typ v1.SubjectType, subject string, labels map[string]string) (*v1.CreateApiKeyResponse, error) {
	secret := auth.NewSecret()
	key := &v1.ApiKey{
		Meta:        &v1.Meta{Name: auth.Hash(secret), Labels: labels},
		SubjectType: typ,
		Subject:     subject,
		ExpireTime:  timestamppb.New(h.now().Add(auth.KeyTTL)),
	}
	created, err := h.store.Create(ctx, store.ApiKeys, key, "")
	if err != nil {
		return nil, storeErr(err)
	}
	return &v1.CreateApiKeyResponse{ApiKey: created.(*v1.ApiKey), Secret: secret}, nil
}

func (h *Hub) mountApiKeys(mux *http.ServeMux) {
	opts := h.handlerOptions()
	create := "/atellar.v1.ApiKeyService/CreateApiKey"
	mux.Handle(create, connect.NewUnaryHandler(create, func(ctx context.Context, req *connect.Request[v1.CreateApiKeyRequest]) (*connect.Response[v1.CreateApiKeyResponse], error) {
		if err := h.authorize(ctx, "api_keys", auth.Write, ""); err != nil {
			return nil, err
		}
		k := req.Msg.GetApiKey()
		switch k.GetSubjectType() {
		case v1.SubjectType_SUBJECT_TYPE_USER:
			if _, err := h.store.Get(ctx, store.Users, "", k.GetSubject()); err != nil {
				return nil, storeErr(err)
			}
		case v1.SubjectType_SUBJECT_TYPE_AUTOMATION:
			if err := validName(k.GetSubject()); err != nil {
				return nil, invalid("%v", err)
			}
		default:
			return nil, invalid("API keys are created for users and automations")
		}
		res, err := h.issueKey(ctx, k.GetSubjectType(), k.GetSubject(), k.GetMeta().GetLabels())
		if err != nil {
			return nil, err
		}
		return connect.NewResponse(res), nil
	}, opts...))

	who := "/atellar.v1.ApiKeyService/WhoAmI"
	mux.Handle(who, connect.NewUnaryHandler(who, func(ctx context.Context, _ *connect.Request[v1.WhoAmIRequest]) (*connect.Response[v1.WhoAmIResponse], error) {
		p := auth.From(ctx)
		scopes, err := h.scopesFor(ctx, p, "")
		if err != nil {
			return nil, storeErr(err)
		}
		return connect.NewResponse(&v1.WhoAmIResponse{SubjectType: p.Type, Subject: p.Name, Scopes: scopes}), nil
	}, opts...))

	renew := "/atellar.v1.ApiKeyService/RenewApiKey"
	mux.Handle(renew, connect.NewUnaryHandler(renew, func(ctx context.Context, _ *connect.Request[v1.RenewApiKeyRequest]) (*connect.Response[v1.CreateApiKeyResponse], error) {
		p := auth.From(ctx)
		if p.KeyHash == "" {
			return nil, connect.NewError(connect.CodeFailedPrecondition, errors.New("this credential cannot be renewed"))
		}
		res, err := h.issueKey(ctx, p.Type, p.Name, nil)
		if err != nil {
			return nil, err
		}
		return connect.NewResponse(res), nil
	}, opts...))
}
