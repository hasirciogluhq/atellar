package hub

import (
	"context"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// Nodes are created by joining; Update only changes labels, annotations and
// unschedulable, the rest is reported by the node's Manager.
func (h *Hub) nodes() kindAPI[v1.Node, *v1.Node, struct{}, v1.ListNodesResponse, v1.NodeEvent] {
	return kindAPI[v1.Node, *v1.Node, struct{}, v1.ListNodesResponse, v1.NodeEvent]{
		kind: store.Nodes, service: "NodeService", singular: "Node", plural: "Nodes",
		list:  func(items []*v1.Node) *v1.ListNodesResponse { return &v1.ListNodesResponse{Items: items} },
		event: func(t v1.EventType, o *v1.Node) *v1.NodeEvent { return &v1.NodeEvent{Type: t, Object: o} },
		update: func(_ context.Context, old, req *v1.Node) (*v1.Node, error) {
			req.Cluster, req.Status = old.Cluster, old.Status
			return req, nil
		},
		// Deleting a node revokes it: its Manager drops it from the cluster
		// and rejects its token once the node is gone from the Hub's list.
		remove: func(ctx context.Context, n *v1.Node) error {
			return h.revokeKeys(ctx, v1.SubjectType_SUBJECT_TYPE_NODE, n.GetMeta().GetName())
		},
	}
}
