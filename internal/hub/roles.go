package hub

import (
	"context"

	"connectrpc.com/connect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/store"
)

func (h *Hub) roles() kindAPI[v1.Role, *v1.Role, v1.CreateRoleRequest, v1.ListRolesResponse, v1.RoleEvent] {
	validate := func(r *v1.Role) error {
		for _, s := range r.GetScopes() {
			if !auth.ValidScope(s) {
				return invalid("unknown scope %q", s)
			}
		}
		return nil
	}
	return kindAPI[v1.Role, *v1.Role, v1.CreateRoleRequest, v1.ListRolesResponse, v1.RoleEvent]{
		kind: store.Roles, service: "RoleService", singular: "Role", plural: "Roles",
		fromCreate: func(r *v1.CreateRoleRequest) (*v1.Role, string) { return r.GetRole(), r.GetRequestId() },
		list:       func(items []*v1.Role) *v1.ListRolesResponse { return &v1.ListRolesResponse{Items: items} },
		event:      func(t v1.EventType, o *v1.Role) *v1.RoleEvent { return &v1.RoleEvent{Type: t, Object: o} },
		prepare: func(_ context.Context, r *v1.Role) error {
			r.Builtin = false
			return validate(r)
		},
		update: func(_ context.Context, old, req *v1.Role) (*v1.Role, error) {
			if old.GetBuiltin() {
				return nil, connect.NewError(connect.CodeFailedPrecondition, errSystem)
			}
			req.Builtin = false
			return req, validate(req)
		},
		remove: func(_ context.Context, r *v1.Role) error {
			if r.GetBuiltin() {
				return connect.NewError(connect.CodeFailedPrecondition, errSystem)
			}
			return nil
		},
	}
}
