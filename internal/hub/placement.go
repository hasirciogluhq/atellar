package hub

import (
	"context"
	"errors"
	"fmt"

	"connectrpc.com/connect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// clusterInfo is what placement knows about a cluster.
type clusterInfo struct {
	cluster *v1.Cluster
	// free CPU millis over its Ready nodes.
	free int64
}

// pickCluster returns the matching cluster with the most free CPU; ties go
// to the first name. Disconnected clusters are skipped: their Manager could
// not start anything.
func pickCluster(clusters []clusterInfo, selector map[string]string) (string, error) {
	best, bestFree := "", int64(-1)
	for _, c := range clusters {
		if !c.cluster.GetStatus().GetConnected() || !store.Matches(selector, c.cluster.GetMeta().GetLabels()) {
			continue
		}
		if c.free > bestFree {
			best, bestFree = c.cluster.GetMeta().GetName(), c.free
		}
	}
	if best == "" {
		return "", errors.New("no connected cluster matches the cluster selector")
	}
	return best, nil
}

// matchingClusters returns every cluster whose labels match (DaemonSets).
func matchingClusters(clusters []clusterInfo, selector map[string]string) []string {
	var out []string
	for _, c := range clusters {
		if store.Matches(selector, c.cluster.GetMeta().GetLabels()) {
			out = append(out, c.cluster.GetMeta().GetName())
		}
	}
	return out
}

func (h *Hub) clusterInfos(ctx context.Context) ([]clusterInfo, error) {
	clusters, err := store.Table[*v1.Cluster]{S: h.store, Kind: store.Clusters}.List(ctx, store.ListOptions{})
	if err != nil {
		return nil, err
	}
	nodes, err := store.Table[*v1.Node]{S: h.store, Kind: store.Nodes}.List(ctx, store.ListOptions{})
	if err != nil {
		return nil, err
	}
	free := map[string]int64{}
	for _, n := range nodes {
		s := n.GetStatus()
		if s.GetState() == v1.NodeState_NODE_STATE_READY && !n.GetUnschedulable() {
			free[n.GetCluster()] += s.GetCapacity().GetCpuMillis() - s.GetAllocated().GetCpuMillis()
		}
	}
	out := make([]clusterInfo, len(clusters))
	for i, c := range clusters {
		out[i] = clusterInfo{cluster: c, free: free[c.GetMeta().GetName()]}
	}
	return out, nil
}

// place picks the cluster for a new single-cluster workload.
func (h *Hub) place(ctx context.Context, p *v1.Placement) (string, error) {
	infos, err := h.clusterInfos(ctx)
	if err != nil {
		return "", storeErr(err)
	}
	cluster, err := pickCluster(infos, p.GetClusterSelector())
	if err != nil {
		return "", connect.NewError(connect.CodeFailedPrecondition, fmt.Errorf("placement: %w", err))
	}
	return cluster, nil
}
