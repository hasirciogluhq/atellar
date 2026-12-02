package hub

import (
	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
)

func (h *Hub) configs() kindAPI[v1.Config, *v1.Config, v1.CreateConfigRequest, v1.ListConfigsResponse, v1.ConfigEvent] {
	return kindAPI[v1.Config, *v1.Config, v1.CreateConfigRequest, v1.ListConfigsResponse, v1.ConfigEvent]{
		kind: store.Configs, service: "ConfigService", singular: "Config", plural: "Configs",
		fromCreate: func(r *v1.CreateConfigRequest) (*v1.Config, string) { return r.GetConfig(), r.GetRequestId() },
		list:       func(items []*v1.Config) *v1.ListConfigsResponse { return &v1.ListConfigsResponse{Items: items} },
		event:      func(t v1.EventType, o *v1.Config) *v1.ConfigEvent { return &v1.ConfigEvent{Type: t, Object: o} },
	}
}
