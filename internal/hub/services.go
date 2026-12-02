package hub

import (
	"context"
	"fmt"
	"net/netip"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/ipam"
	"github.com/hasirciogluhq/atellar/internal/store"
)

func (h *Hub) services() kindAPI[v1.Service, *v1.Service, v1.CreateServiceRequest, v1.ListServicesResponse, v1.ServiceEvent] {
	return kindAPI[v1.Service, *v1.Service, v1.CreateServiceRequest, v1.ListServicesResponse, v1.ServiceEvent]{
		kind: store.Services, service: "ServiceService", singular: "Service", plural: "Services",
		fromCreate: func(r *v1.CreateServiceRequest) (*v1.Service, string) { return r.GetService(), r.GetRequestId() },
		list:       func(items []*v1.Service) *v1.ListServicesResponse { return &v1.ListServicesResponse{Items: items} },
		event:      func(t v1.EventType, o *v1.Service) *v1.ServiceEvent { return &v1.ServiceEvent{Type: t, Object: o} },
		prepare: func(ctx context.Context, s *v1.Service) error {
			if s.Mode == v1.ServiceMode_SERVICE_MODE_UNSPECIFIED {
				s.Mode = v1.ServiceMode_SERVICE_MODE_VIP
			}
			if err := validatePorts(s.GetPorts()); err != nil {
				return err
			}
			s.Status = &v1.ServiceStatus{}
			if s.Mode != v1.ServiceMode_SERVICE_MODE_VIP {
				return nil
			}
			return h.allocateServiceIPs(ctx, s)
		},
		update: func(_ context.Context, old, req *v1.Service) (*v1.Service, error) {
			if req.Mode != old.Mode && req.Mode != v1.ServiceMode_SERVICE_MODE_UNSPECIFIED {
				return nil, invalid("the mode of a Service never changes")
			}
			req.Mode, req.Status = old.Mode, old.Status
			return req, validatePorts(req.GetPorts())
		},
	}
}

func validatePorts(ports []*v1.ServicePort) error {
	if len(ports) == 0 {
		return invalid("at least one port is required")
	}
	seen := map[string]bool{}
	for _, p := range ports {
		if p.Protocol == v1.Protocol_PROTOCOL_UNSPECIFIED {
			p.Protocol = v1.Protocol_PROTOCOL_TCP
		}
		if p.TargetPort == 0 {
			p.TargetPort = p.Port
		}
		if p.Port <= 0 || p.Port > 65535 || p.TargetPort <= 0 || p.TargetPort > 65535 {
			return invalid("port %d -> %d out of range", p.Port, p.TargetPort)
		}
		key := fmt.Sprintf("%d/%s", p.Port, p.Protocol)
		if seen[key] {
			return invalid("duplicate port %s", key)
		}
		seen[key] = true
	}
	return nil
}

// allocateServiceIPs takes the next ServiceIP pair: from the global service
// pool for Default namespaces, from the namespace's service CIDRs for
// Private ones. Counters never repeat, so a deleted Service's IP is never
// handed out again while the pool lasts.
func (h *Hub) allocateServiceIPs(ctx context.Context, s *v1.Service) error {
	ns, err := store.Table[*v1.Namespace]{S: h.store, Kind: store.Namespaces}.Get(ctx, "", s.GetMeta().GetNamespace())
	if err != nil {
		return storeErr(err)
	}
	pool4, pool6, scope := h.cfg.ServicePool4, h.cfg.ServicePool6, "default"
	if ns.GetNetworkType() == v1.NetworkType_NETWORK_TYPE_PRIVATE {
		pool4, pool6 = prefixes(ns.GetServiceCidrs())
		scope = fmt.Sprint(ns.GetNamespaceId())
	}
	ip4, err := h.nextIP(ctx, "svc4/"+scope, pool4)
	if err != nil {
		return err
	}
	ip6, err := h.nextIP(ctx, "svc6/"+scope, pool6)
	if err != nil {
		return err
	}
	s.Status.Ipv4, s.Status.Ipv6 = ip4.String(), ip6.String()
	return nil
}

// nextIP returns the next address of pool from a counter, skipping the
// network address.
func (h *Hub) nextIP(ctx context.Context, counter string, pool netip.Prefix) (netip.Addr, error) {
	n, err := h.store.Next(ctx, counter)
	if err != nil {
		return netip.Addr{}, storeErr(err)
	}
	addr, err := ipam.Nth(pool, n)
	if err != nil {
		return netip.Addr{}, invalid("pool %s: %v", pool, err)
	}
	return addr, nil
}
