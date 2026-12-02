package hub

import (
	"context"
	"errors"
	"net/http"
	"time"

	"connectrpc.com/connect"
	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/store"
)

const defaultTokenTTL = 24 * time.Hour

var errBadToken = errors.New("join token is invalid, expired or used up")

// Join tokens are named by the hash of their secret; Create is served by
// mountJoinTokens because it returns the secret once.
func (h *Hub) joinTokens() kindAPI[v1.JoinToken, *v1.JoinToken, struct{}, v1.ListJoinTokensResponse, v1.JoinTokenEvent] {
	return kindAPI[v1.JoinToken, *v1.JoinToken, struct{}, v1.ListJoinTokensResponse, v1.JoinTokenEvent]{
		kind: store.JoinTokens, service: "JoinTokenService", singular: "JoinToken", plural: "JoinTokens",
		list: func(items []*v1.JoinToken) *v1.ListJoinTokensResponse {
			return &v1.ListJoinTokensResponse{Items: items}
		},
		event: func(t v1.EventType, o *v1.JoinToken) *v1.JoinTokenEvent {
			return &v1.JoinTokenEvent{Type: t, Object: o}
		},
		update: func(_ context.Context, old, req *v1.JoinToken) (*v1.JoinToken, error) {
			req.Kind, req.Cluster, req.Uses = old.Kind, old.Cluster, old.Uses
			return req, nil
		},
	}
}

func (h *Hub) mountJoinTokens(mux *http.ServeMux) {
	proc := "/atellar.v1.JoinTokenService/CreateJoinToken"
	mux.Handle(proc, connect.NewUnaryHandler(proc, func(ctx context.Context, req *connect.Request[v1.CreateJoinTokenRequest]) (*connect.Response[v1.CreateJoinTokenResponse], error) {
		if err := h.authorize(ctx, "join_tokens", auth.Write, ""); err != nil {
			return nil, err
		}
		t := req.Msg.GetJoinToken()
		if t == nil {
			return nil, invalid("join_token is required")
		}
		if err := validName(t.GetCluster()); err != nil {
			return nil, invalid("cluster: %v", err)
		}
		switch t.GetKind() {
		case v1.JoinTokenKind_JOIN_TOKEN_KIND_NODE:
			if _, err := h.store.Get(ctx, store.Clusters, "", t.GetCluster()); err != nil {
				return nil, storeErr(err)
			}
		case v1.JoinTokenKind_JOIN_TOKEN_KIND_MANAGER:
		default:
			return nil, invalid("kind must be node or manager")
		}
		if t.GetExpireTime() == nil {
			t.ExpireTime = timestamppb.New(h.now().Add(defaultTokenTTL))
		}
		secret := auth.NewSecret()
		t.Meta = &v1.Meta{Name: auth.Hash(secret), Labels: t.GetMeta().GetLabels()}
		t.Uses = 0
		created, err := h.store.Create(ctx, store.JoinTokens, t, req.Msg.GetRequestId())
		if err != nil {
			return nil, storeErr(err)
		}
		return connect.NewResponse(&v1.CreateJoinTokenResponse{
			JoinToken: created.(*v1.JoinToken), Secret: secret, CaCertHash: h.CAHash(),
		}), nil
	}, h.handlerOptions()...))
}

// consumeToken checks and uses a join token of the given kind.
func (h *Hub) consumeToken(ctx context.Context, secret string, kind v1.JoinTokenKind) (*v1.JoinToken, error) {
	table := store.Table[*v1.JoinToken]{S: h.store, Kind: store.JoinTokens}
	valid := false
	t, err := table.Mutate(ctx, "", auth.Hash(secret), func(t *v1.JoinToken) bool {
		valid = t.GetKind() == kind && h.now().Before(t.GetExpireTime().AsTime()) &&
			(t.GetMaxUses() == 0 || t.GetUses() < t.GetMaxUses())
		if valid {
			t.Uses++
		}
		return valid
	})
	if errors.Is(err, store.ErrNotFound) || err == nil && !valid {
		return nil, connect.NewError(connect.CodePermissionDenied, errBadToken)
	}
	if err != nil {
		return nil, storeErr(err)
	}
	return t, nil
}
