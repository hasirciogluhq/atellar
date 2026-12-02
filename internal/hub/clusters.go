package hub

import (
	"context"
	"errors"
	"fmt"

	"connectrpc.com/connect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/store"
)

var errSystem = errors.New("system objects cannot be changed")

func (h *Hub) clusters() kindAPI[v1.Cluster, *v1.Cluster, v1.CreateClusterRequest, v1.ListClustersResponse, v1.ClusterEvent] {
	return kindAPI[v1.Cluster, *v1.Cluster, v1.CreateClusterRequest, v1.ListClustersResponse, v1.ClusterEvent]{
		kind: store.Clusters, service: "ClusterService", singular: "Cluster", plural: "Clusters",
		fromCreate: func(r *v1.CreateClusterRequest) (*v1.Cluster, string) { return r.GetCluster(), r.GetRequestId() },
		list:       func(items []*v1.Cluster) *v1.ListClustersResponse { return &v1.ListClustersResponse{Items: items} },
		event:      func(t v1.EventType, o *v1.Cluster) *v1.ClusterEvent { return &v1.ClusterEvent{Type: t, Object: o} },
		prepare: func(ctx context.Context, c *v1.Cluster) error {
			c.Status = nil
			return h.ensureClusterKey(ctx, c.GetMeta().GetName())
		},
		update: func(_ context.Context, old, req *v1.Cluster) (*v1.Cluster, error) {
			req.Status = old.Status
			return req, nil
		},
		remove: func(ctx context.Context, c *v1.Cluster) error {
			nodes, err := h.store.List(ctx, store.Nodes, store.ListOptions{Fields: map[string]string{"cluster": c.GetMeta().GetName()}})
			if err != nil {
				return storeErr(err)
			}
			if len(nodes) > 0 {
				return connect.NewError(connect.CodeFailedPrecondition, fmt.Errorf("cluster still has %d nodes", len(nodes)))
			}
			return h.revokeKeys(ctx, v1.SubjectType_SUBJECT_TYPE_MANAGER, c.GetMeta().GetName())
		},
	}
}

// ensureClusterKey creates the key that signs a cluster's node and workload tokens.
func (h *Hub) ensureClusterKey(ctx context.Context, cluster string) error {
	if _, err := h.clusterKey(ctx, cluster); err == nil {
		return nil
	}
	return storeErr(h.store.SetKey(ctx, "clusterkey/"+cluster, h.crypt.seal([]byte(auth.NewSecret())), 0))
}

func (h *Hub) clusterKey(ctx context.Context, cluster string) ([]byte, error) {
	keys, err := h.store.ListKeys(ctx, "clusterkey/"+cluster)
	if err != nil {
		return nil, err
	}
	sealed, ok := keys["clusterkey/"+cluster]
	if !ok {
		return nil, store.ErrNotFound
	}
	return h.crypt.open(sealed)
}

// revokeKeys deletes every API key of a subject.
func (h *Hub) revokeKeys(ctx context.Context, typ v1.SubjectType, subject string) error {
	keys, err := h.store.List(ctx, store.ApiKeys, store.ListOptions{Fields: map[string]string{
		"subject_type": store.EnumName(typ), "subject": subject,
	}})
	if err != nil {
		return storeErr(err)
	}
	for _, k := range keys {
		if _, err := h.store.Delete(ctx, store.ApiKeys, "", k.GetMeta().GetName()); err != nil && !errors.Is(err, store.ErrNotFound) {
			return storeErr(err)
		}
	}
	return nil
}
