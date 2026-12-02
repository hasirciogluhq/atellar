package hub

import (
	"context"

	"connectrpc.com/connect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// DaemonSets have no single cluster: every Manager whose cluster matches the
// placement gets them through its sync stream.
func (h *Hub) daemonSets() kindAPI[v1.DaemonSet, *v1.DaemonSet, v1.CreateDaemonSetRequest, v1.ListDaemonSetsResponse, v1.DaemonSetEvent] {
	return kindAPI[v1.DaemonSet, *v1.DaemonSet, v1.CreateDaemonSetRequest, v1.ListDaemonSetsResponse, v1.DaemonSetEvent]{
		kind: store.DaemonSets, service: "DaemonSetService", singular: "DaemonSet", plural: "DaemonSets",
		fromCreate: func(r *v1.CreateDaemonSetRequest) (*v1.DaemonSet, string) { return r.GetDaemonSet(), r.GetRequestId() },
		list: func(items []*v1.DaemonSet) *v1.ListDaemonSetsResponse {
			return &v1.ListDaemonSetsResponse{Items: items}
		},
		event: func(t v1.EventType, o *v1.DaemonSet) *v1.DaemonSetEvent {
			return &v1.DaemonSetEvent{Type: t, Object: o}
		},
		prepare: func(_ context.Context, d *v1.DaemonSet) error {
			d.Status = nil
			return validateSpec(d.GetMeta().GetNamespace(), d.GetTemplate().GetSpec())
		},
		update: func(_ context.Context, old, req *v1.DaemonSet) (*v1.DaemonSet, error) {
			if old.GetMeta().GetNamespace() == auth.SystemNamespace {
				return nil, connect.NewError(connect.CodeFailedPrecondition, errSystem)
			}
			req.Status = old.Status
			return req, validateSpec(req.GetMeta().GetNamespace(), req.GetTemplate().GetSpec())
		},
		remove: func(_ context.Context, d *v1.DaemonSet) error {
			if d.GetMeta().GetNamespace() == auth.SystemNamespace {
				return connect.NewError(connect.CodeFailedPrecondition, errSystem)
			}
			return nil
		},
	}
}
