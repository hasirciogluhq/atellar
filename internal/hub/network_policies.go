package hub

import (
	"context"
	"net/netip"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// NetworkPolicies only exist in Default namespaces: Private namespaces are
// isolated by their own routing domain.
func (h *Hub) networkPolicies() kindAPI[v1.NetworkPolicy, *v1.NetworkPolicy, v1.CreateNetworkPolicyRequest, v1.ListNetworkPoliciesResponse, v1.NetworkPolicyEvent] {
	validate := func(ctx context.Context, p *v1.NetworkPolicy) error {
		ns, err := store.Table[*v1.Namespace]{S: h.store, Kind: store.Namespaces}.Get(ctx, "", p.GetMeta().GetNamespace())
		if err != nil {
			return storeErr(err)
		}
		if ns.GetNetworkType() != v1.NetworkType_NETWORK_TYPE_DEFAULT {
			return invalid("NetworkPolicy applies to Default namespaces only")
		}
		for _, r := range append(append([]*v1.PolicyRule{}, p.GetIngress()...), p.GetEgress()...) {
			for _, peer := range r.GetPeers() {
				if c := peer.GetCidr(); c != "" {
					if _, err := netip.ParsePrefix(c); err != nil {
						return invalid("peer cidr %q: %v", c, err)
					}
				}
			}
			for _, port := range r.GetPorts() {
				if port.GetPort() < 0 || port.GetPort() > 65535 {
					return invalid("port %d out of range", port.GetPort())
				}
				if port.Protocol == v1.Protocol_PROTOCOL_UNSPECIFIED {
					port.Protocol = v1.Protocol_PROTOCOL_TCP
				}
			}
		}
		return nil
	}
	return kindAPI[v1.NetworkPolicy, *v1.NetworkPolicy, v1.CreateNetworkPolicyRequest, v1.ListNetworkPoliciesResponse, v1.NetworkPolicyEvent]{
		kind: store.NetworkPolicies, service: "NetworkPolicyService", singular: "NetworkPolicy", plural: "NetworkPolicies",
		fromCreate: func(r *v1.CreateNetworkPolicyRequest) (*v1.NetworkPolicy, string) {
			return r.GetNetworkPolicy(), r.GetRequestId()
		},
		list: func(items []*v1.NetworkPolicy) *v1.ListNetworkPoliciesResponse {
			return &v1.ListNetworkPoliciesResponse{Items: items}
		},
		event: func(t v1.EventType, o *v1.NetworkPolicy) *v1.NetworkPolicyEvent {
			return &v1.NetworkPolicyEvent{Type: t, Object: o}
		},
		prepare: validate,
		update: func(ctx context.Context, _, req *v1.NetworkPolicy) (*v1.NetworkPolicy, error) {
			return req, validate(ctx, req)
		},
	}
}
