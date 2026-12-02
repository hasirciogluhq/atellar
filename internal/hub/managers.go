package hub

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"net/netip"
	"slices"
	"strconv"
	"sync"

	"connectrpc.com/connect"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/api/atellar/v1/atellarv1connect"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/ipam"
	"github.com/hasirciogluhq/atellar/internal/pki"
	"github.com/hasirciogluhq/atellar/internal/store"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

// managerConn is the open sync stream of one cluster's Manager.
type managerConn struct {
	cluster string
	feed    *stream.Feed
	// out carries messages that are not part of the feed (log requests,
	// container deletes); dropped when the Manager is gone.
	out    chan *v1.HubUpdate
	cancel context.CancelFunc
	// state mirrors the Manager's state stream; only the receive loop uses it.
	state *stream.Mirror
}

// hubService implements atellarv1connect.HubServiceHandler for Managers.
type hubService struct{ h *Hub }

func (h *Hub) mountHubService(mux *http.ServeMux) {
	path, handler := atellarv1connect.NewHubServiceHandler(hubService{h}, h.handlerOptions()...)
	mux.Handle(path, handler)
}

// manager returns the cluster of the calling Manager.
func (h *Hub) manager(ctx context.Context) (string, error) {
	p := auth.From(ctx)
	if p == nil || !auth.Allows(p.Scopes, auth.ManagerSync) {
		return "", connect.NewError(connect.CodePermissionDenied, errors.New("only Managers may call this"))
	}
	return p.Cluster, nil
}

func (s hubService) RegisterManager(ctx context.Context, req *connect.Request[v1.RegisterManagerRequest]) (*connect.Response[v1.RegisterManagerResponse], error) {
	h := s.h
	t, err := h.consumeToken(ctx, req.Msg.GetToken(), v1.JoinTokenKind_JOIN_TOKEN_KIND_MANAGER)
	if err != nil {
		return nil, err
	}
	cluster := t.GetCluster()
	if _, err := h.store.Create(ctx, store.Clusters, &v1.Cluster{Meta: &v1.Meta{Name: cluster}}, ""); err != nil && !errors.Is(err, store.ErrExists) {
		return nil, storeErr(err)
	}
	if err := h.ensureClusterKey(ctx, cluster); err != nil {
		return nil, err
	}
	key, err := h.clusterKey(ctx, cluster)
	if err != nil {
		return nil, storeErr(err)
	}
	cert, err := h.signCSR(req.Msg.GetCsrPem(), pki.Identity{Kind: pki.KindManager, Cluster: cluster, Name: "manager"})
	if err != nil {
		return nil, err
	}
	apiKey, err := h.issueKey(ctx, v1.SubjectType_SUBJECT_TYPE_MANAGER, cluster, nil)
	if err != nil {
		return nil, err
	}
	h.log.Info("manager registered", "cluster", cluster)
	return connect.NewResponse(&v1.RegisterManagerResponse{
		Cluster: cluster, ApiKey: apiKey.GetSecret(), CaPem: string(h.ca.PEM), CertPem: string(cert), ClusterKey: key,
	}), nil
}

func (s hubService) RegisterNode(ctx context.Context, req *connect.Request[v1.RegisterNodeRequest]) (*connect.Response[v1.RegisterNodeResponse], error) {
	h := s.h
	cluster, err := h.manager(ctx)
	if err != nil {
		return nil, err
	}
	name := req.Msg.GetName()
	if err := validName(name); err != nil {
		return nil, invalid("%v", err)
	}
	if _, err := h.store.Get(ctx, store.Nodes, "", name); err == nil {
		return nil, connect.NewError(connect.CodeAlreadyExists, fmt.Errorf("node %q already exists; delete it before joining again", name))
	}
	t, err := h.consumeToken(ctx, req.Msg.GetToken(), v1.JoinTokenKind_JOIN_TOKEN_KIND_NODE)
	if err != nil {
		return nil, err
	}
	if t.GetCluster() != cluster {
		return nil, connect.NewError(connect.CodePermissionDenied, fmt.Errorf("token is for cluster %q, not %q", t.GetCluster(), cluster))
	}
	backbone, err := h.nextIP(ctx, "backbone", h.cfg.BackbonePool)
	if err != nil {
		return nil, err
	}
	node := &v1.Node{
		Meta:    &v1.Meta{Name: name, Labels: req.Msg.GetLabels()},
		Cluster: cluster,
		Status: &v1.NodeStatus{
			State:              v1.NodeState_NODE_STATE_NOT_READY,
			BackboneIp:         backbone.String(),
			WireguardPublicKey: req.Msg.GetWireguardPublicKey(),
		},
	}
	if _, err := h.store.Create(ctx, store.Nodes, node, ""); err != nil {
		return nil, storeErr(err)
	}
	creds, err := h.nodeCredentials(ctx, cluster, name, backbone.String(), req.Msg.GetCsrPem())
	if err != nil {
		return nil, err
	}
	h.log.Info("node registered", "cluster", cluster, "node", name, "backbone", backbone)
	return connect.NewResponse(&v1.RegisterNodeResponse{
		Node: name, Cluster: cluster, ApiKey: creds.GetApiKey(), BackboneIp: backbone.String(),
		CertPem: creds.GetCertPem(), CaPem: string(h.ca.PEM),
	}), nil
}

func (s hubService) RenewNode(ctx context.Context, req *connect.Request[v1.RenewNodeRequest]) (*connect.Response[v1.RenewNodeResponse], error) {
	h := s.h
	cluster, err := h.manager(ctx)
	if err != nil {
		return nil, err
	}
	node, err := store.Table[*v1.Node]{S: h.store, Kind: store.Nodes}.Get(ctx, "", req.Msg.GetNode())
	if err != nil {
		return nil, storeErr(err)
	}
	if node.GetCluster() != cluster {
		return nil, connect.NewError(connect.CodePermissionDenied, errors.New("node belongs to another cluster"))
	}
	creds, err := h.nodeCredentials(ctx, cluster, node.GetMeta().GetName(), node.GetStatus().GetBackboneIp(), req.Msg.GetCsrPem())
	if err != nil {
		return nil, err
	}
	return connect.NewResponse(creds), nil
}

// nodeCredentials signs a node token with the cluster key, records its hash
// for listing and revocation, and signs the node certificate.
func (h *Hub) nodeCredentials(ctx context.Context, cluster, node, backbone, csrPEM string) (*v1.RenewNodeResponse, error) {
	key, err := h.clusterKey(ctx, cluster)
	if err != nil {
		return nil, storeErr(err)
	}
	token := auth.Sign(key, v1.SubjectType_SUBJECT_TYPE_NODE, node, cluster, h.now())
	record := &v1.ApiKey{
		Meta:        &v1.Meta{Name: auth.Hash(token)},
		SubjectType: v1.SubjectType_SUBJECT_TYPE_NODE,
		Subject:     node,
		ExpireTime:  timestamppb.New(h.now().Add(auth.KeyTTL)),
	}
	if _, err := h.store.Create(ctx, store.ApiKeys, record, ""); err != nil {
		return nil, storeErr(err)
	}
	cert, err := h.signCSR(csrPEM, pki.Identity{Kind: pki.KindNode, Cluster: cluster, Name: node, SANs: []string{backbone}})
	if err != nil {
		return nil, err
	}
	return &v1.RenewNodeResponse{ApiKey: token, CertPem: string(cert)}, nil
}

func (h *Hub) signCSR(csrPEM string, id pki.Identity) ([]byte, error) {
	pub, err := pki.ParseCSR([]byte(csrPEM))
	if err != nil {
		return nil, invalid("csr: %v", err)
	}
	cert, err := h.ca.Sign(pub, id, h.now())
	if err != nil {
		return nil, connect.NewError(connect.CodeInternal, err)
	}
	return cert, nil
}

func (s hubService) IssueCertificate(ctx context.Context, req *connect.Request[v1.IssueCertificateRequest]) (*connect.Response[v1.IssueCertificateResponse], error) {
	h := s.h
	cluster, err := h.manager(ctx)
	if err != nil {
		return nil, err
	}
	id := pki.Identity{Kind: pki.KindManager, Cluster: cluster, Name: "manager"}
	if w := req.Msg.GetWorkload(); w != "" {
		if _, ok := auth.WorkloadScopes[w]; !ok {
			return nil, invalid("unknown workload %q", w)
		}
		id = pki.Identity{Kind: pki.KindWorkload, Cluster: cluster, Name: w}
	}
	cert, err := h.signCSR(req.Msg.GetCsrPem(), id)
	if err != nil {
		return nil, err
	}
	return connect.NewResponse(&v1.IssueCertificateResponse{CertPem: string(cert)}), nil
}

// AllocateBlock hands the cluster a new block for a namespace: from the
// global pool for Default namespaces, from the namespace's CIDR for Private
// ones. The block's CIDR is its unique name, so concurrent Hubs cannot hand
// out the same block twice.
func (s hubService) AllocateBlock(ctx context.Context, req *connect.Request[v1.AllocateBlockRequest]) (*connect.Response[v1.IPBlock], error) {
	h := s.h
	cluster, err := h.manager(ctx)
	if err != nil {
		return nil, err
	}
	nss, err := store.Table[*v1.Namespace]{S: h.store, Kind: store.Namespaces}.List(ctx, store.ListOptions{
		Fields: map[string]string{"namespace_id": strconv.FormatUint(uint64(req.Msg.GetNamespaceId()), 10)},
	})
	if err != nil || len(nss) == 0 {
		return nil, connect.NewError(connect.CodeNotFound, fmt.Errorf("namespace %d", req.Msg.GetNamespaceId()))
	}
	ns := nss[0]
	family := req.Msg.GetFamily()
	pool, bits := h.cfg.DefaultPool4, ipam.BlockBits4
	if family == 6 {
		pool, bits = h.cfg.DefaultPool6, ipam.BlockBits6
	} else if family != 4 {
		return nil, invalid("family must be 4 or 6")
	}
	if ns.GetNetworkType() == v1.NetworkType_NETWORK_TYPE_PRIVATE {
		v4, v6 := prefixes(ns.GetCidrs())
		pool = v4
		if family == 6 {
			pool = v6
		}
		bits = max(bits, pool.Bits())
	}
	blocks := store.Table[*v1.IPBlock]{S: h.store, Kind: store.IPBlocks}
	for {
		all, err := blocks.List(ctx, store.ListOptions{})
		if err != nil {
			return nil, storeErr(err)
		}
		var used []netip.Prefix
		for _, b := range all {
			p, err := netip.ParsePrefix(b.GetCidr())
			// Private namespaces may overlap others; only their own blocks count.
			if err == nil && pool.Overlaps(p) && (ns.GetNetworkType() == v1.NetworkType_NETWORK_TYPE_DEFAULT || b.GetNamespaceId() == ns.GetNamespaceId()) {
				used = append(used, p)
			}
		}
		next, err := ipam.NextBlock(pool, bits, used)
		if err != nil {
			return nil, connect.NewError(connect.CodeResourceExhausted, fmt.Errorf("namespace %s: %w", ns.GetMeta().GetName(), err))
		}
		name := next.String()
		if ns.GetNetworkType() == v1.NetworkType_NETWORK_TYPE_PRIVATE {
			name = fmt.Sprintf("%d-%s", ns.GetNamespaceId(), next)
		}
		b, err := blocks.Create(ctx, &v1.IPBlock{
			Meta: &v1.Meta{Name: name}, Cluster: cluster, NamespaceId: ns.GetNamespaceId(), Cidr: next.String(),
		}, "")
		if errors.Is(err, store.ErrExists) {
			continue
		}
		if err != nil {
			return nil, storeErr(err)
		}
		return connect.NewResponse(b), nil
	}
}

func (s hubService) Sync(ctx context.Context, bidi *connect.BidiStream[v1.ManagerMessage, v1.HubUpdate]) error {
	h := s.h
	cluster, err := h.manager(ctx)
	if err != nil {
		return err
	}
	ctx, cancel := context.WithCancel(ctx)
	// The handler must outlive its writer: the stream is closed on return.
	var writer sync.WaitGroup
	defer writer.Wait()
	defer cancel()
	conn := &managerConn{cluster: cluster, feed: stream.NewFeed(), out: make(chan *v1.HubUpdate, 64), cancel: cancel, state: stream.NewMirror()}
	h.mu.Lock()
	if old := h.managers[cluster]; old != nil {
		old.cancel()
	}
	h.managers[cluster] = conn
	h.mu.Unlock()
	h.hold(ctx, cluster)
	defer func() {
		h.mu.Lock()
		current := h.managers[cluster] == conn
		if current {
			delete(h.managers, cluster)
		}
		h.mu.Unlock()
		if ctx := context.WithoutCancel(ctx); current && h.release(ctx, cluster) {
			h.setConnected(ctx, cluster, false, "")
		}
	}()
	if err := h.rebuild(ctx, conn); err != nil {
		return err
	}
	h.log.Info("manager connected", "cluster", cluster)

	// One writer: the stream is not safe for concurrent sends.
	changes := make(chan *v1.Changes)
	go func() {
		_ = conn.feed.Serve(ctx, func(c *v1.Changes) error {
			select {
			case changes <- c:
				return nil
			case <-ctx.Done():
				return ctx.Err()
			}
		})
	}()
	writer.Go(func() {
		defer cancel()
		for {
			var msg *v1.HubUpdate
			select {
			case <-ctx.Done():
				return
			case c := <-changes:
				msg = &v1.HubUpdate{Msg: &v1.HubUpdate_Changes{Changes: c}}
			case msg = <-conn.out:
			}
			if bidi.Send(msg) != nil {
				return
			}
		}
	})

	for {
		msg, err := bidi.Receive()
		if err != nil {
			if ctx.Err() != nil {
				return nil
			}
			return err
		}
		if err := h.handleManager(ctx, conn, msg); err != nil {
			h.log.Warn("manager message", "cluster", cluster, "err", err)
		}
	}
}

// holds reports whether this Hub holds the cluster's Manager stream.
func (h *Hub) holds(cluster string) bool {
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.managers[cluster] != nil
}

// sendToManager queues a message for a cluster's Manager; it is dropped
// when the Manager is not connected (it resyncs on reconnect).
func (h *Hub) sendToManager(cluster string, msg *v1.HubUpdate) bool {
	h.mu.Lock()
	conn := h.managers[cluster]
	h.mu.Unlock()
	if conn == nil {
		return false
	}
	select {
	case conn.out <- msg:
		return true
	default:
		return false
	}
}

func (h *Hub) setConnected(ctx context.Context, cluster string, connected bool, ver string) {
	_, err := store.Table[*v1.Cluster]{S: h.store, Kind: store.Clusters}.Mutate(ctx, "", cluster, func(c *v1.Cluster) bool {
		if c.Status == nil {
			c.Status = &v1.ClusterStatus{}
		}
		changed := c.Status.Connected != connected || ver != "" && c.Status.ManagerVersion != ver
		c.Status.Connected = connected
		if ver != "" {
			c.Status.ManagerVersion = ver
		}
		c.Status.LastSeen = timestamppb.New(h.now())
		return changed || connected
	})
	if err != nil {
		h.log.Warn("cluster status", "cluster", cluster, "err", err)
	}
}

// handleManager applies one message of a Manager.
func (h *Hub) handleManager(ctx context.Context, conn *managerConn, msg *v1.ManagerMessage) error {
	cluster := conn.cluster
	switch m := msg.Msg.(type) {
	case *v1.ManagerMessage_Report:
		h.setConnected(ctx, cluster, true, m.Report.GetVersion())
	case *v1.ManagerMessage_State:
		wasSynced := conn.state.Synced()
		for _, u := range conn.state.Apply(m.State) {
			if err := h.applyState(ctx, cluster, u); err != nil {
				h.log.Warn("manager state", "cluster", cluster, "key", u.Key, "err", err)
			}
		}
		if !wasSynced && conn.state.Synced() {
			return h.pruneCluster(ctx, cluster, conn.state.Items())
		}
	case *v1.ManagerMessage_Event:
		return h.upsertEvent(ctx, cluster, m.Event)
	case *v1.ManagerMessage_Flows:
		for _, f := range m.Flows.GetFlows() {
			f.Cluster = cluster
			h.flows.Publish(f)
		}
		return h.store.AppendFlows(ctx, m.Flows.GetFlows())
	case *v1.ManagerMessage_Log:
		h.mu.Lock()
		ch := h.logs[m.Log.GetId()]
		h.mu.Unlock()
		if ch != nil {
			select {
			case ch <- m.Log:
			default:
			}
		}
	}
	return nil
}

// applyState stores one change of a Manager's state.
func (h *Hub) applyState(ctx context.Context, cluster string, u stream.Update) error {
	if u.Put == nil {
		switch o := stream.Unwrap(u.Old).(type) {
		case *v1.Container:
			return h.containerGone(ctx, cluster, o.GetMeta().GetNamespace(), o.GetMeta().GetName())
		case *v1.Segment:
			_, err := h.store.Delete(ctx, store.Segments, "", o.GetMeta().GetName())
			return ignoreNotFound(err)
		case *v1.Path:
			_, err := h.store.Delete(ctx, store.Paths, "", o.GetMeta().GetName())
			return ignoreNotFound(err)
		}
		return nil
	}
	switch o := stream.Unwrap(u.Put).(type) {
	case *v1.Node:
		_, err := store.Table[*v1.Node]{S: h.store, Kind: store.Nodes}.Mutate(ctx, "", o.GetMeta().GetName(), func(n *v1.Node) bool {
			if n.GetCluster() != cluster {
				return false
			}
			st := proto.Clone(o.GetStatus()).(*v1.NodeStatus)
			st.BackboneIp = n.GetStatus().GetBackboneIp()
			if proto.Equal(st, n.GetStatus()) {
				return false
			}
			n.Status = st
			return true
		})
		return ignoreNotFound(err)
	case *v1.Container:
		return h.upsertContainer(ctx, cluster, o)
	case *v1.Segment:
		return h.upsertSegment(ctx, cluster, o)
	case *v1.Path:
		return h.upsertPath(ctx, o)
	default:
		return h.workloadStatus(ctx, cluster, u.Put)
	}
}

// pruneCluster removes what a Manager's first full snapshot no longer
// contains: workload containers, its segments and the paths it owns (those
// whose node_a is in its cluster).
func (h *Hub) pruneCluster(ctx context.Context, cluster string, items map[string]*v1.Resource) error {
	has := func(kind string, o store.Object) bool { _, ok := items[stream.ObjectKey(kind, o)]; return ok }
	containers, err := store.Table[*v1.Container]{S: h.store, Kind: store.Containers}.List(ctx, store.ListOptions{Fields: map[string]string{"cluster": cluster}})
	if err != nil {
		return err
	}
	for _, c := range containers {
		if !has("containers", c) {
			if err := h.containerGone(ctx, cluster, c.GetMeta().GetNamespace(), c.GetMeta().GetName()); err != nil {
				return err
			}
		}
	}
	segments, err := h.store.List(ctx, store.Segments, store.ListOptions{Fields: map[string]string{"cluster": cluster}})
	if err != nil {
		return err
	}
	for _, s := range segments {
		if !has("segments", s) {
			if _, err := h.store.Delete(ctx, store.Segments, "", s.GetMeta().GetName()); ignoreNotFound(err) != nil {
				return err
			}
		}
	}
	nodes, err := store.Table[*v1.Node]{S: h.store, Kind: store.Nodes}.List(ctx, store.ListOptions{Fields: map[string]string{"cluster": cluster}})
	if err != nil {
		return err
	}
	for _, n := range nodes {
		paths, err := h.store.List(ctx, store.Paths, store.ListOptions{Fields: map[string]string{"node_a": n.GetMeta().GetName()}})
		if err != nil {
			return err
		}
		for _, p := range paths {
			if !has("paths", p) {
				if _, err := h.store.Delete(ctx, store.Paths, "", p.GetMeta().GetName()); ignoreNotFound(err) != nil {
					return err
				}
			}
		}
	}
	return nil
}

func ignoreNotFound(err error) error {
	if errors.Is(err, store.ErrNotFound) {
		return nil
	}
	return err
}

// upsertContainer stores a container's runtime state. Containers the
// Manager created for workloads appear in the Hub this way.
func (h *Hub) upsertContainer(ctx context.Context, cluster string, c *v1.Container) error {
	if c.GetStatus().GetCluster() != cluster {
		return fmt.Errorf("container %s/%s reported for another cluster", c.GetMeta().GetNamespace(), c.GetMeta().GetName())
	}
	table := store.Table[*v1.Container]{S: h.store, Kind: store.Containers}
	_, err := table.Mutate(ctx, c.GetMeta().GetNamespace(), c.GetMeta().GetName(), func(old *v1.Container) bool {
		if old.GetStatus().GetCluster() != cluster || proto.Equal(old.GetStatus(), c.GetStatus()) && old.GetRevision() == c.GetRevision() {
			return false
		}
		old.Status, old.Revision = c.GetStatus(), c.GetRevision()
		if c.GetOwner() != "" {
			old.Spec, old.Owner = c.GetSpec(), c.GetOwner()
		}
		return true
	})
	if errors.Is(err, store.ErrNotFound) && c.GetOwner() != "" {
		n := proto.Clone(c).(*v1.Container)
		n.Meta = &v1.Meta{Name: c.GetMeta().GetName(), Namespace: c.GetMeta().GetNamespace(), Labels: c.GetMeta().GetLabels()}
		_, err = table.Create(ctx, n, "")
		return ignoreExists(err)
	}
	return ignoreNotFound(err)
}

// containerGone removes a workload container; standalone containers stay
// until a user deletes them.
func (h *Hub) containerGone(ctx context.Context, cluster, namespace, name string) error {
	c, err := store.Table[*v1.Container]{S: h.store, Kind: store.Containers}.Get(ctx, namespace, name)
	if err != nil {
		return ignoreNotFound(err)
	}
	if c.GetOwner() == "" || c.GetStatus().GetCluster() != cluster {
		return nil
	}
	_, err = h.store.Delete(ctx, store.Containers, namespace, name)
	return ignoreNotFound(err)
}

func (h *Hub) upsertEvent(ctx context.Context, cluster string, e *v1.Event) error {
	e.Cluster = cluster
	table := store.Table[*v1.Event]{S: h.store, Kind: store.Events}
	_, err := table.Mutate(ctx, e.GetMeta().GetNamespace(), e.GetMeta().GetName(), func(old *v1.Event) bool {
		meta := old.Meta
		proto.Reset(old)
		proto.Merge(old, e)
		old.Meta = meta
		return true
	})
	if errors.Is(err, store.ErrNotFound) {
		e.Meta = &v1.Meta{Name: e.GetMeta().GetName(), Namespace: e.GetMeta().GetNamespace()}
		_, err = table.Create(ctx, e, "")
		if errors.Is(err, store.ErrExists) || errors.Is(err, store.ErrNotFound) {
			return nil
		}
	}
	return err
}

// workloadStatus stores the status a Manager computed for a workload, and
// creates the Jobs its CronJobs started.
func (h *Hub) workloadStatus(ctx context.Context, cluster string, r *v1.Resource) error {
	switch w := r.Kind.(type) {
	case *v1.Resource_Deployment:
		_, err := store.Table[*v1.Deployment]{S: h.store, Kind: store.Deployments}.Mutate(ctx, w.Deployment.GetMeta().GetNamespace(), w.Deployment.GetMeta().GetName(), func(d *v1.Deployment) bool {
			st := proto.Clone(w.Deployment.GetStatus()).(*v1.DeploymentStatus)
			st.Cluster, st.Revision = d.GetStatus().GetCluster(), d.GetStatus().GetRevision()
			if d.GetStatus().GetCluster() != cluster || proto.Equal(st, d.GetStatus()) {
				return false
			}
			d.Status = st
			return true
		})
		return ignoreNotFound(err)
	case *v1.Resource_DaemonSet:
		return h.daemonSetStatus(ctx, cluster, w.DaemonSet)
	case *v1.Resource_Job:
		j := w.Job
		table := store.Table[*v1.Job]{S: h.store, Kind: store.Jobs}
		_, err := table.Mutate(ctx, j.GetMeta().GetNamespace(), j.GetMeta().GetName(), func(old *v1.Job) bool {
			if old.GetStatus().GetCluster() != cluster || proto.Equal(old.GetStatus(), j.GetStatus()) {
				return false
			}
			old.Status = j.GetStatus()
			return true
		})
		if errors.Is(err, store.ErrNotFound) && j.GetOwner() != "" {
			n := proto.Clone(j).(*v1.Job)
			n.Meta = &v1.Meta{Name: j.GetMeta().GetName(), Namespace: j.GetMeta().GetNamespace(), Labels: j.GetMeta().GetLabels()}
			n.Status.Cluster = cluster
			_, err = table.Create(ctx, n, "")
			if errors.Is(err, store.ErrExists) {
				return nil
			}
		}
		return ignoreNotFound(err)
	case *v1.Resource_CronJob:
		_, err := store.Table[*v1.CronJob]{S: h.store, Kind: store.CronJobs}.Mutate(ctx, w.CronJob.GetMeta().GetNamespace(), w.CronJob.GetMeta().GetName(), func(c *v1.CronJob) bool {
			st := proto.Clone(w.CronJob.GetStatus()).(*v1.CronJobStatus)
			st.Cluster = c.GetStatus().GetCluster()
			if st.Cluster != cluster || proto.Equal(st, c.GetStatus()) {
				return false
			}
			c.Status = st
			return true
		})
		return ignoreNotFound(err)
	}
	return nil
}

// daemonSetStatus sums the per-cluster counts every Manager reports.
func (h *Hub) daemonSetStatus(ctx context.Context, cluster string, d *v1.DaemonSet) error {
	prefix := "dsstatus/" + d.GetMeta().GetNamespace() + "/" + d.GetMeta().GetName() + "/"
	b, _ := proto.Marshal(d.GetStatus())
	if err := h.store.SetKey(ctx, prefix+cluster, b, 0); err != nil {
		return err
	}
	all, err := h.store.ListKeys(ctx, prefix)
	if err != nil {
		return err
	}
	sum := &v1.DaemonSetStatus{}
	for k, v := range all {
		var st v1.DaemonSetStatus
		if proto.Unmarshal(v, &st) != nil {
			continue
		}
		sum.Clusters = append(sum.Clusters, k[len(prefix):])
		sum.Desired += st.GetDesired()
		sum.Ready += st.GetReady()
	}
	slices.Sort(sum.Clusters)
	_, err = store.Table[*v1.DaemonSet]{S: h.store, Kind: store.DaemonSets}.Mutate(ctx, d.GetMeta().GetNamespace(), d.GetMeta().GetName(), func(old *v1.DaemonSet) bool {
		if proto.Equal(old.GetStatus(), sum) {
			return false
		}
		old.Status = sum
		return true
	})
	return ignoreNotFound(err)
}

func ignoreExists(err error) error {
	if errors.Is(err, store.ErrExists) {
		return nil
	}
	return err
}

func isNotFound(err error) bool { return errors.Is(err, store.ErrNotFound) }
