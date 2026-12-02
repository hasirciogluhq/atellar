package hub

import (
	"context"
	"net/netip"
	"slices"

	"connectrpc.com/connect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/store"
)

func (h *Hub) namespaces() kindAPI[v1.Namespace, *v1.Namespace, v1.CreateNamespaceRequest, v1.ListNamespacesResponse, v1.NamespaceEvent] {
	return kindAPI[v1.Namespace, *v1.Namespace, v1.CreateNamespaceRequest, v1.ListNamespacesResponse, v1.NamespaceEvent]{
		kind: store.Namespaces, service: "NamespaceService", singular: "Namespace", plural: "Namespaces",
		fromCreate: func(r *v1.CreateNamespaceRequest) (*v1.Namespace, string) { return r.GetNamespace(), r.GetRequestId() },
		list: func(items []*v1.Namespace) *v1.ListNamespacesResponse {
			return &v1.ListNamespacesResponse{Items: items}
		},
		event: func(t v1.EventType, o *v1.Namespace) *v1.NamespaceEvent {
			return &v1.NamespaceEvent{Type: t, Object: o}
		},
		prepare: h.prepareNamespace,
		update: func(_ context.Context, old, req *v1.Namespace) (*v1.Namespace, error) {
			if req.NetworkType != old.NetworkType && req.NetworkType != v1.NetworkType_NETWORK_TYPE_UNSPECIFIED ||
				req.NamespaceId != old.NamespaceId && req.NamespaceId != 0 ||
				!slices.Equal(req.Cidrs, old.Cidrs) && len(req.Cidrs) > 0 ||
				!slices.Equal(req.ServiceCidrs, old.ServiceCidrs) && len(req.ServiceCidrs) > 0 {
				return nil, invalid("network type, ID and CIDRs of a namespace never change")
			}
			req.NetworkType, req.NamespaceId, req.Cidrs, req.ServiceCidrs = old.NetworkType, old.NamespaceId, old.Cidrs, old.ServiceCidrs
			return req, nil
		},
		remove: h.removeNamespace,
	}
}

func (h *Hub) prepareNamespace(ctx context.Context, ns *v1.Namespace) error {
	if ns.NetworkType == v1.NetworkType_NETWORK_TYPE_UNSPECIFIED {
		ns.NetworkType = v1.NetworkType_NETWORK_TYPE_DEFAULT
	}
	if ns.RuntimeClass == v1.RuntimeClass_RUNTIME_CLASS_UNSPECIFIED {
		ns.RuntimeClass = v1.RuntimeClass_RUNTIME_CLASS_RUNC
	}
	switch ns.NetworkType {
	case v1.NetworkType_NETWORK_TYPE_DEFAULT:
		if len(ns.Cidrs)+len(ns.ServiceCidrs) > 0 {
			return invalid("Default namespaces use the global pools; CIDRs are only for Private namespaces")
		}
	case v1.NetworkType_NETWORK_TYPE_PRIVATE:
		if err := dualStack("cidrs", ns.Cidrs); err != nil {
			return err
		}
		if err := dualStack("service_cidrs", ns.ServiceCidrs); err != nil {
			return err
		}
	}
	id, err := h.store.Next(ctx, "namespace_id")
	if err != nil {
		return storeErr(err)
	}
	ns.NamespaceId = uint32(id)
	return nil
}

// dualStack requires exactly one IPv4 and one IPv6 prefix.
func dualStack(field string, cidrs []string) error {
	var v4, v6 int
	for _, c := range cidrs {
		p, err := netip.ParsePrefix(c)
		if err != nil || p != p.Masked() {
			return invalid("%s: %q is not a network prefix", field, c)
		}
		if p.Addr().Is4() {
			v4++
		} else {
			v6++
		}
	}
	if v4 != 1 || v6 != 1 {
		return invalid("%s: want one IPv4 and one IPv6 prefix (dual stack is mandatory)", field)
	}
	return nil
}

// removeNamespace deletes everything inside the namespace first.
func (h *Hub) removeNamespace(ctx context.Context, ns *v1.Namespace) error {
	if ns.GetMeta().GetName() == auth.SystemNamespace {
		return connect.NewError(connect.CodeFailedPrecondition, errSystem)
	}
	for _, k := range store.Kinds {
		if !k.Namespaced {
			continue
		}
		objs, err := h.store.List(ctx, k, store.ListOptions{Namespace: ns.GetMeta().GetName()})
		if err != nil {
			return storeErr(err)
		}
		for _, o := range objs {
			if _, err := h.store.Delete(ctx, k, o.GetMeta().GetNamespace(), o.GetMeta().GetName()); err != nil {
				return storeErr(err)
			}
		}
	}
	return nil
}

// prefixes splits a namespace's CIDR list by family.
func prefixes(cidrs []string) (v4, v6 netip.Prefix) {
	for _, c := range cidrs {
		p, err := netip.ParsePrefix(c)
		if err != nil {
			continue
		}
		if p.Addr().Is4() {
			v4 = p
		} else {
			v6 = p
		}
	}
	return v4, v6
}
