package hub

import (
	"context"
	"fmt"
	"strconv"
	"strings"

	"connectrpc.com/connect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
)

func (h *Hub) ingresses() kindAPI[v1.Ingress, *v1.Ingress, v1.CreateIngressRequest, v1.ListIngressesResponse, v1.IngressEvent] {
	return kindAPI[v1.Ingress, *v1.Ingress, v1.CreateIngressRequest, v1.ListIngressesResponse, v1.IngressEvent]{
		kind: store.Ingresses, service: "IngressService", singular: "Ingress", plural: "Ingresses",
		fromCreate: func(r *v1.CreateIngressRequest) (*v1.Ingress, string) { return r.GetIngress(), r.GetRequestId() },
		list:       func(items []*v1.Ingress) *v1.ListIngressesResponse { return &v1.ListIngressesResponse{Items: items} },
		event:      func(t v1.EventType, o *v1.Ingress) *v1.IngressEvent { return &v1.IngressEvent{Type: t, Object: o} },
		prepare: func(ctx context.Context, i *v1.Ingress) error {
			i.Status = nil
			if err := h.validateIngress(ctx, i); err != nil {
				return err
			}
			return h.setCertificateReady(ctx, i)
		},
		update: func(ctx context.Context, old, req *v1.Ingress) (*v1.Ingress, error) {
			req.Status = old.Status
			if err := h.validateIngress(ctx, req); err != nil {
				return nil, err
			}
			return req, h.setCertificateReady(ctx, req)
		},
	}
}

// validateIngress checks fields and that no other Ingress uses the same
// host and path, or the same public TCP port; every ingress node serves
// every Ingress, so both are global.
func (h *Hub) validateIngress(ctx context.Context, i *v1.Ingress) error {
	if i.Protocol == v1.IngressProtocol_INGRESS_PROTOCOL_UNSPECIFIED {
		i.Protocol = v1.IngressProtocol_INGRESS_PROTOCOL_HTTP
	}
	if i.GetService() == "" || i.GetServicePort() <= 0 || i.GetServicePort() > 65535 {
		return invalid("service and service_port are required")
	}
	switch i.Protocol {
	case v1.IngressProtocol_INGRESS_PROTOCOL_HTTP:
		if i.GetHost() == "" || validHost(i.GetHost()) != nil {
			return invalid("host %q is not a valid DNS name", i.GetHost())
		}
		if i.Path == "" {
			i.Path = "/"
		}
		if i.Path[0] != '/' {
			return invalid("path must start with /")
		}
		i.Port = 0
	case v1.IngressProtocol_INGRESS_PROTOCOL_TCP:
		if i.GetPort() <= 0 || i.GetPort() > 65535 || i.GetPort() == 80 || i.GetPort() == 443 {
			return invalid("tcp port %d is out of range or reserved for HTTP(S)", i.GetPort())
		}
		i.Host, i.Path = "", ""
	}
	all, err := store.Table[*v1.Ingress]{S: h.store, Kind: store.Ingresses}.List(ctx, store.ListOptions{
		Fields: map[string]string{"protocol": store.EnumName(i.Protocol)},
	})
	if err != nil {
		return storeErr(err)
	}
	self := i.GetMeta().GetNamespace() + "/" + i.GetMeta().GetName()
	for _, o := range all {
		if o.GetMeta().GetNamespace()+"/"+o.GetMeta().GetName() == self {
			continue
		}
		if o.GetHost() == i.GetHost() && o.GetPath() == i.GetPath() && o.GetPort() == i.GetPort() {
			what := i.GetHost() + i.GetPath()
			if i.Protocol == v1.IngressProtocol_INGRESS_PROTOCOL_TCP {
				what = "port " + strconv.Itoa(int(i.GetPort()))
			}
			return connect.NewError(connect.CodeAlreadyExists, fmt.Errorf("%s is already used by ingress %s/%s", what, o.GetMeta().GetNamespace(), o.GetMeta().GetName()))
		}
	}
	return nil
}

// validHost accepts DNS names made of valid labels.
func validHost(host string) error {
	if len(host) > 253 {
		return fmt.Errorf("host too long")
	}
	for _, label := range strings.Split(host, ".") {
		if err := validName(label); err != nil {
			return err
		}
	}
	return nil
}
