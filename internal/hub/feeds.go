package hub

import (
	"context"
	"time"

	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

const (
	// rebuildDelay coalesces bursts of writes into one feed rebuild.
	rebuildDelay   = 200 * time.Millisecond
	eventRetention = time.Hour
)

// quiet kinds never change what a Manager needs.
var quiet = map[*store.Kind]bool{
	store.Events: true, store.ApiKeys: true, store.JoinTokens: true, store.Users: true,
	store.Roles: true, store.RoleBindings: true,
}

// background rebuilds the Manager feeds after writes and prunes old events.
func (h *Hub) background(ctx context.Context) {
	sub := h.store.Subscribe()
	defer func() { sub.Cancel() }()
	timer := time.NewTimer(time.Hour)
	timer.Stop()
	prune := time.NewTicker(time.Minute)
	defer prune.Stop()
	announce := time.NewTicker(peerRefresh)
	defer announce.Stop()
	h.announce(ctx)
	for {
		select {
		case <-ctx.Done():
			return
		case e, ok := <-sub.C():
			if !ok {
				// Missed events: resubscribe and rebuild everything.
				sub = h.store.Subscribe()
				timer.Reset(rebuildDelay)
				continue
			}
			if !quiet[e.Kind] {
				timer.Reset(rebuildDelay)
			}
		case <-timer.C:
			h.mu.Lock()
			conns := make([]*managerConn, 0, len(h.managers))
			for _, c := range h.managers {
				conns = append(conns, c)
			}
			h.mu.Unlock()
			for _, c := range conns {
				if err := h.rebuild(ctx, c); err != nil {
					h.log.Warn("rebuild feed", "cluster", c.cluster, "err", err)
				}
			}
		case <-prune.C:
			h.pruneEvents(ctx)
		case <-announce.C:
			h.announce(ctx)
		}
	}
}

func (h *Hub) pruneEvents(ctx context.Context) {
	evs, err := store.Table[*v1.Event]{S: h.store, Kind: store.Events}.List(ctx, store.ListOptions{})
	if err != nil {
		return
	}
	cutoff := h.now().Add(-eventRetention)
	for _, e := range evs {
		if e.GetLastTime().AsTime().Before(cutoff) {
			_, _ = h.store.Delete(ctx, store.Events, e.GetMeta().GetNamespace(), e.GetMeta().GetName())
		}
	}
}

// rebuild recomputes what a cluster's Manager needs; the feed only sends
// what changed.
func (h *Hub) rebuild(ctx context.Context, c *managerConn) error {
	items, err := h.desired(ctx, c.cluster)
	if err != nil {
		return err
	}
	c.feed.Sync("", items)
	return nil
}

// desired is everything a cluster's Manager gets from the Hub: global
// objects, the workloads placed on it, its IP blocks, and the nodes and
// ready endpoints of other clusters for cross-cluster routes and peering.
func (h *Hub) desired(ctx context.Context, cluster string) (map[string]*v1.Resource, error) {
	out := map[string]*v1.Resource{
		stream.Key("cluster_config", cluster): stream.Wrap(&v1.ClusterConfig{Cluster: cluster}),
	}
	add := func(kind string, objs []store.Object, keep func(store.Object) bool) {
		for _, o := range objs {
			if keep == nil || keep(o) {
				out[stream.ObjectKey(kind, o)] = stream.Wrap(o)
			}
		}
	}
	list := func(k *store.Kind, fields map[string]string) ([]store.Object, error) {
		return h.store.List(ctx, k, store.ListOptions{Fields: fields})
	}
	inCluster := map[string]string{"cluster": cluster}

	for _, k := range []*store.Kind{store.Namespaces, store.Services, store.Ingresses, store.NetworkPolicies, store.Configs} {
		objs, err := list(k, nil)
		if err != nil {
			return nil, err
		}
		add(k.Table, objs, nil)
	}
	secrets, err := list(store.Secrets, nil)
	if err != nil {
		return nil, err
	}
	for _, s := range secrets {
		out[stream.ObjectKey("secrets", s)] = stream.Wrap(h.openedSecret(s.(*v1.Secret)))
	}
	for _, k := range []*store.Kind{store.Deployments, store.Jobs, store.CronJobs, store.IPBlocks, store.Segments} {
		objs, err := list(k, inCluster)
		if err != nil {
			return nil, err
		}
		add(k.Table, objs, nil)
	}
	clusterObj, err := store.Table[*v1.Cluster]{S: h.store, Kind: store.Clusters}.Get(ctx, "", cluster)
	if err != nil {
		return nil, err
	}
	dss, err := list(store.DaemonSets, nil)
	if err != nil {
		return nil, err
	}
	add("daemon_sets", dss, func(o store.Object) bool {
		return store.Matches(o.(*v1.DaemonSet).GetPlacement().GetClusterSelector(), clusterObj.GetMeta().GetLabels())
	})

	nodes, err := store.Table[*v1.Node]{S: h.store, Kind: store.Nodes}.List(ctx, store.ListOptions{})
	if err != nil {
		return nil, err
	}
	backbone := map[string]string{}
	local := map[string]bool{}
	for _, n := range nodes {
		backbone[n.GetMeta().GetName()] = n.GetStatus().GetBackboneIp()
		local[n.GetMeta().GetName()] = n.GetCluster() == cluster
		out[stream.ObjectKey("nodes", n)] = stream.Wrap(n)
	}
	paths, err := list(store.Paths, nil)
	if err != nil {
		return nil, err
	}
	add("paths", paths, func(o store.Object) bool {
		p := o.(*v1.Path)
		return local[p.GetNodeA()] || local[p.GetNodeB()]
	})

	nss, err := store.Table[*v1.Namespace]{S: h.store, Kind: store.Namespaces}.List(ctx, store.ListOptions{})
	if err != nil {
		return nil, err
	}
	nsID := map[string]uint32{}
	for _, ns := range nss {
		nsID[ns.GetMeta().GetName()] = ns.GetNamespaceId()
	}
	containers, err := store.Table[*v1.Container]{S: h.store, Kind: store.Containers}.List(ctx, store.ListOptions{})
	if err != nil {
		return nil, err
	}
	for _, c := range containers {
		st := c.GetStatus()
		switch {
		case st.GetCluster() == cluster && c.GetOwner() == "":
			out[stream.ObjectKey("containers", c)] = stream.Wrap(c)
		case st.GetCluster() != cluster && st.GetIpv4() != "" && st.GetPhase() == v1.ContainerPhase_CONTAINER_PHASE_RUNNING:
			ep := &v1.Endpoint{
				Namespace: c.GetMeta().GetNamespace(), NamespaceId: nsID[c.GetMeta().GetNamespace()],
				Name: c.GetMeta().GetName(), Ipv4: st.GetIpv4(), Ipv6: st.GetIpv6(),
				Labels: c.GetMeta().GetLabels(), Cluster: st.GetCluster(), Node: st.GetNode(),
				NodeBackboneIp: backbone[st.GetNode()], Ready: st.GetReady(),
			}
			out[stream.ObjectKey("endpoints", c)] = stream.Wrap(ep)
		}
	}
	return out, nil
}

// upsertSegment stores a discovered segment, keeping the operator's trust flag.
func (h *Hub) upsertSegment(ctx context.Context, cluster string, s *v1.Segment) error {
	s.Cluster = cluster
	table := store.Table[*v1.Segment]{S: h.store, Kind: store.Segments}
	_, err := table.Mutate(ctx, "", s.GetMeta().GetName(), func(old *v1.Segment) bool {
		next := proto.Clone(s).(*v1.Segment)
		next.Meta, next.Trusted = old.Meta, old.Trusted
		if proto.Equal(next, old) {
			return false
		}
		proto.Reset(old)
		proto.Merge(old, next)
		return true
	})
	if err == nil || !isNotFound(err) {
		return err
	}
	s.Meta = &v1.Meta{Name: s.GetMeta().GetName()}
	s.Trusted = false
	_, err = table.Create(ctx, s, "")
	return ignoreExists(err)
}

// upsertPath stores a computed path, keeping the operator's override.
func (h *Hub) upsertPath(ctx context.Context, p *v1.Path) error {
	table := store.Table[*v1.Path]{S: h.store, Kind: store.Paths}
	_, err := table.Mutate(ctx, "", p.GetMeta().GetName(), func(old *v1.Path) bool {
		next := proto.Clone(p).(*v1.Path)
		next.Meta, next.Override = old.Meta, old.Override
		if proto.Equal(next, old) {
			return false
		}
		proto.Reset(old)
		proto.Merge(old, next)
		return true
	})
	if err == nil || !isNotFound(err) {
		return err
	}
	p.Meta = &v1.Meta{Name: p.GetMeta().GetName()}
	p.Override = nil
	_, err = table.Create(ctx, p, "")
	return ignoreExists(err)
}
