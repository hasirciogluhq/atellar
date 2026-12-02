package hub

import (
	"context"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
)

func (h *Hub) roleBindings() kindAPI[v1.RoleBinding, *v1.RoleBinding, v1.CreateRoleBindingRequest, v1.ListRoleBindingsResponse, v1.RoleBindingEvent] {
	validate := func(ctx context.Context, b *v1.RoleBinding) error {
		switch b.GetSubjectType() {
		case v1.SubjectType_SUBJECT_TYPE_USER, v1.SubjectType_SUBJECT_TYPE_AUTOMATION:
		default:
			return invalid("role bindings are for users and automations")
		}
		if b.GetSubject() == "" {
			return invalid("subject is required")
		}
		if _, err := h.store.Get(ctx, store.Roles, "", b.GetRole()); err != nil {
			return storeErr(err)
		}
		if ns := b.GetScopeNamespace(); ns != "" {
			if _, err := h.store.Get(ctx, store.Namespaces, "", ns); err != nil {
				return storeErr(err)
			}
		}
		return nil
	}
	return kindAPI[v1.RoleBinding, *v1.RoleBinding, v1.CreateRoleBindingRequest, v1.ListRoleBindingsResponse, v1.RoleBindingEvent]{
		kind: store.RoleBindings, service: "RoleBindingService", singular: "RoleBinding", plural: "RoleBindings",
		fromCreate: func(r *v1.CreateRoleBindingRequest) (*v1.RoleBinding, string) {
			return r.GetRoleBinding(), r.GetRequestId()
		},
		list: func(items []*v1.RoleBinding) *v1.ListRoleBindingsResponse {
			return &v1.ListRoleBindingsResponse{Items: items}
		},
		event: func(t v1.EventType, o *v1.RoleBinding) *v1.RoleBindingEvent {
			return &v1.RoleBindingEvent{Type: t, Object: o}
		},
		prepare: validate,
		update: func(ctx context.Context, _, req *v1.RoleBinding) (*v1.RoleBinding, error) {
			return req, validate(ctx, req)
		},
	}
}
