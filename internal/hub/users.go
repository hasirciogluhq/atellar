package hub

import (
	"context"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
)

func (h *Hub) users() kindAPI[v1.User, *v1.User, v1.CreateUserRequest, v1.ListUsersResponse, v1.UserEvent] {
	return kindAPI[v1.User, *v1.User, v1.CreateUserRequest, v1.ListUsersResponse, v1.UserEvent]{
		kind: store.Users, service: "UserService", singular: "User", plural: "Users",
		fromCreate: func(r *v1.CreateUserRequest) (*v1.User, string) { return r.GetUser(), r.GetRequestId() },
		list:       func(items []*v1.User) *v1.ListUsersResponse { return &v1.ListUsersResponse{Items: items} },
		event:      func(t v1.EventType, o *v1.User) *v1.UserEvent { return &v1.UserEvent{Type: t, Object: o} },
		remove: func(ctx context.Context, u *v1.User) error {
			return h.revokeKeys(ctx, v1.SubjectType_SUBJECT_TYPE_USER, u.GetMeta().GetName())
		},
	}
}
