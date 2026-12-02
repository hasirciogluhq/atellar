package manager

import (
	"context"
	"crypto/rand"
	"encoding/binary"
	"errors"
	"net/netip"
	"time"

	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/ipam"
	"github.com/hasirciogluhq/atellar/internal/manager/controller"
	"github.com/hasirciogluhq/atellar/internal/manager/scheduler"
	"github.com/hasirciogluhq/atellar/internal/network/policy"
	"github.com/hasirciogluhq/atellar/internal/store"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

const (
	// resyncEvery re-runs the loop without changes: node states, CronJobs
	// and hole-punch timeouts depend on time.
	resyncEvery    = 5 * time.Second
	reconcileDelay = 100 * time.Millisecond
	evictedTTL     = 24 * time.Hour
)

// view is the Hub's state for this cluster, indexed for one pass.
type view struct {
	namespaces  map[string]*v1.Namespace
	services    []*v1.Service
	ingresses   []*v1.Ingress
	policies    []*v1.NetworkPolicy
	configs     map[string]*v1.Config // by namespace/name
	secrets     map[string]*v1.Secret
	deployments []*v1.Deployment
	daemonSets  []*v1.DaemonSet
	jobs        []*v1.Job
	cronJobs    []*v1.CronJob
	blocks      []*v1.IPBlock
	segments    map[string]*v1.Segment
	nodes       map[string]*v1.Node // every cluster
	paths       []*v1.Path
	containers  []*v1.Container // standalone, placed on this cluster
	endpoints   []*v1.Endpoint  // containers of other clusters
}

func nsName(o interface{ GetMeta() *v1.Meta }) string {
	return o.GetMeta().GetNamespace() + "/" + o.GetMeta().GetName()
}

func (m *Manager) view() (*view, bool) {
	v := &view{
		namespaces: map[string]*v1.Namespace{}, configs: map[string]*v1.Config{}, secrets: map[string]*v1.Secret{},
		segments: map[string]*v1.Segment{}, nodes: map[string]*v1.Node{},
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	for _, r := range m.mirror.Items() {
		switch o := stream.Unwrap(r).(type) {
		case *v1.Namespace:
			v.namespaces[o.GetMeta().GetName()] = o
		case *v1.Service:
			v.services = append(v.services, o)
		case *v1.Ingress:
			v.ingresses = append(v.ingresses, o)
		case *v1.NetworkPolicy:
			v.policies = append(v.policies, o)
		case *v1.Config:
			v.configs[nsName(o)] = o
		case *v1.Secret:
			v.secrets[nsName(o)] = o
		case *v1.Deployment:
			v.deployments = append(v.deployments, o)
		case *v1.DaemonSet:
			v.daemonSets = append(v.daemonSets, o)
		case *v1.Job:
			v.jobs = append(v.jobs, o)
		case *v1.CronJob:
			v.cronJobs = append(v.cronJobs, o)
		case *v1.IPBlock:
			v.blocks = append(v.blocks, o)
		case *v1.Segment:
			v.segments[o.GetMeta().GetName()] = o
		case *v1.Node:
			v.nodes[o.GetMeta().GetName()] = o
		case *v1.Path:
			v.paths = append(v.paths, o)
		case *v1.Container:
			v.containers = append(v.containers, o)
		case *v1.Endpoint:
			v.endpoints = append(v.endpoints, o)
		}
	}
	return v, m.hubSynced
}

// loop runs reconcile passes on changes and on a timer.
func (m *Manager) loop(ctx context.Context) {
	sub := m.store.Subscribe()
	defer func() { sub.Cancel() }()
	tick := time.NewTicker(resyncEvery)
	defer tick.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case _, ok := <-sub.C():
			if !ok {
				sub = m.store.Subscribe()
			}
		case <-m.kick:
		case <-tick.C:
		}
		// Coalesce the burst that woke us up.
		select {
		case <-ctx.Done():
			return
		case <-time.After(reconcileDelay):
		}
	drain:
		for {
			select {
			case <-sub.C():
			case <-m.kick:
			default:
				break drain
			}
		}
		if err := m.reconcile(ctx); err != nil && ctx.Err() == nil {
			m.log.Warn("reconcile", "err", err)
		}
	}
}

// state is the cluster as the store has it, for one pass.
type state struct {
	v          *view
	nodes      []*v1.Node
	containers []*v1.Container
	// statuses go to the Hub with the cluster state.
	statuses map[string]*v1.Resource
	compiled *policy.Compiled
}

func (m *Manager) reconcile(ctx context.Context) error {
	v, synced := m.view()
	st := &state{v: v, statuses: map[string]*v1.Resource{}}
	var err error
	if st.nodes, err = m.nodeTable().List(ctx, store.ListOptions{}); err != nil {
		return err
	}
	if synced {
		if err := m.syncNodes(ctx, st); err != nil {
			return err
		}
	}
	if err := m.nodeStates(ctx, st); err != nil {
		return err
	}
	if st.containers, err = m.containerTable().List(ctx, store.ListOptions{}); err != nil {
		return err
	}
	if synced {
		if err := m.runControllers(ctx, st); err != nil {
			return err
		}
	}
	if err := m.place(ctx, st); err != nil {
		return err
	}
	m.planPaths(st)
	m.publish(st)
	m.rebuildFeeds(ctx, st)
	return nil
}

// syncNodes restores nodes the Hub has but the store lost (a restart on
// the memory store) and copies what operators set in the Hub. Removal
// follows the Hub's delete events (see revokeNode).
func (m *Manager) syncNodes(ctx context.Context, st *state) error {
	local := map[string]bool{}
	for _, n := range st.nodes {
		local[n.GetMeta().GetName()] = true
	}
	for name, hn := range st.v.nodes {
		if hn.GetCluster() != m.cluster() || local[name] {
			continue
		}
		n := proto.Clone(hn).(*v1.Node)
		n.Meta = &v1.Meta{Name: name, Labels: hn.GetMeta().GetLabels()}
		created, err := m.nodeTable().Create(ctx, n, "")
		if err != nil && !errors.Is(err, store.ErrExists) {
			return err
		}
		if err == nil {
			st.nodes = append(st.nodes, created)
		}
	}
	// Labels and unschedulable are set in the Hub.
	for _, n := range st.nodes {
		hn := st.v.nodes[n.GetMeta().GetName()]
		if hn == nil {
			continue // joined, not in the Hub's feed yet
		}
		if proto.Equal(&v1.Meta{Labels: n.GetMeta().GetLabels()}, &v1.Meta{Labels: hn.GetMeta().GetLabels()}) && n.GetUnschedulable() == hn.GetUnschedulable() {
			continue
		}
		n.Meta.Labels, n.Unschedulable = hn.GetMeta().GetLabels(), hn.GetUnschedulable()
		if _, err := m.nodeTable().Update(ctx, n); err != nil {
			return err
		}
	}
	return nil
}

// nodeStates moves nodes between Ready, NotReady and Lost, and evicts the
// movable containers of lost nodes so their controllers replace them.
func (m *Manager) nodeStates(ctx context.Context, st *state) error {
	now := m.now()
	for _, n := range st.nodes {
		name := n.GetMeta().GetName()
		m.mu.Lock()
		hb, peer := m.heartbeat[name], m.peerSeen[name]
		m.mu.Unlock()
		if hb.IsZero() {
			// Not heard from since this replica started: trust the store,
			// but give every node the full grace period after a join or a
			// Manager start before it can be lost.
			hb = latest(n.GetStatus().GetLastHeartbeat().AsTime(), n.GetMeta().GetCreateTime().AsTime(), m.started)
		}
		state := controller.NodeState(hb, peer, now)
		if state == n.GetStatus().GetState() {
			continue
		}
		m.log.Info("node state", "node", name, "state", state)
		if n.Status == nil {
			n.Status = &v1.NodeStatus{}
		}
		n.Status.State = state
		if _, err := m.nodeTable().Update(ctx, n); err != nil {
			return err
		}
		if state != v1.NodeState_NODE_STATE_LOST {
			continue
		}
		cs, err := m.containerTable().List(ctx, store.ListOptions{Fields: map[string]string{"node": name}})
		if err != nil {
			return err
		}
		for _, c := range cs {
			if controller.Movable(c) {
				if err := m.deleteContainer(ctx, c.GetMeta().GetNamespace(), c.GetMeta().GetName(), true); err != nil {
					return err
				}
			}
		}
	}
	return nil
}

func latest(ts ...time.Time) time.Time {
	var out time.Time
	for _, t := range ts {
		if t.After(out) {
			out = t
		}
	}
	return out
}

// runControllers runs the controllers. It only runs once the Hub state is
// complete, so nothing is removed for lack of knowledge.
func (m *Manager) runControllers(ctx context.Context, st *state) error {
	now := m.now()
	owned := map[string][]*v1.Container{}
	present := map[string]*v1.Container{}
	for _, c := range st.containers {
		present[nsName(c)] = c
		if c.GetOwner() != "" {
			key := c.GetMeta().GetNamespace() + "/" + c.GetOwner()
			owned[key] = append(owned[key], c)
		}
	}
	live := map[string]bool{}
	var res controller.Result
	add := func(r controller.Result) {
		res.Create = append(res.Create, r.Create...)
		res.Delete = append(res.Delete, r.Delete...)
	}

	// Standalone containers come from the Hub.
	for _, hc := range st.v.containers {
		live[nsName(hc)] = true
		if c := present[nsName(hc)]; c != nil {
			if !proto.Equal(c.GetSpec(), hc.GetSpec()) || !proto.Equal(c.GetPlacement(), hc.GetPlacement()) {
				c.Spec, c.Placement, c.FailurePolicy = hc.GetSpec(), hc.GetPlacement(), hc.GetFailurePolicy()
				if _, err := m.containerTable().Update(ctx, c); err != nil {
					return err
				}
			}
			continue
		}
		c := proto.Clone(hc).(*v1.Container)
		c.Meta = &v1.Meta{Name: hc.GetMeta().GetName(), Namespace: hc.GetMeta().GetNamespace(), Labels: hc.GetMeta().GetLabels()}
		c.Status = &v1.ContainerStatus{Cluster: m.cluster(), Phase: v1.ContainerPhase_CONTAINER_PHASE_PENDING}
		if _, err := m.containerTable().Create(ctx, c, ""); err != nil && !errors.Is(err, store.ErrExists) {
			return err
		}
	}

	ownerKey := func(o interface{ GetMeta() *v1.Meta }, kind string) string {
		k := o.GetMeta().GetNamespace() + "/" + controller.Owner(kind, o.GetMeta().GetName())
		live[k] = true
		return k
	}
	for _, d := range st.v.deployments {
		r, s := controller.Deployment(d, owned[ownerKey(d, "deployment")])
		add(r)
		if s != nil {
			st.statuses[stream.ObjectKey("deployments", d)] = stream.Wrap(&v1.Deployment{Meta: metaOf(d), Status: s})
		}
	}
	for _, ds := range st.v.daemonSets {
		r, s := controller.DaemonSet(ds, st.nodes, owned[ownerKey(ds, "daemonset")])
		add(r)
		st.statuses[stream.ObjectKey("daemon_sets", ds)] = stream.Wrap(&v1.DaemonSet{Meta: metaOf(ds), Status: s})
	}
	jobs, err := m.jobs(ctx, st, now)
	if err != nil {
		return err
	}
	for _, j := range jobs {
		r, s := controller.Job(j, owned[ownerKey(j, "job")], now)
		add(r)
		s.Cluster = m.cluster()
		st.statuses[stream.ObjectKey("jobs", j)] = stream.Wrap(&v1.Job{Meta: metaOf(j), Spec: j.GetSpec(), Owner: j.GetOwner(), Status: s})
	}

	// Containers whose owner is gone, and standalone ones deleted in the Hub.
	for _, c := range st.containers {
		key := nsName(c)
		if c.GetOwner() != "" {
			key = c.GetMeta().GetNamespace() + "/" + c.GetOwner()
		}
		if !live[key] {
			res.Delete = append(res.Delete, c)
		}
	}
	for _, c := range res.Delete {
		if err := m.deleteContainer(ctx, c.GetMeta().GetNamespace(), c.GetMeta().GetName(), false); err != nil {
			return err
		}
	}
	for _, c := range res.Create {
		if err := m.createContainer(ctx, c); err != nil {
			return err
		}
	}
	if len(res.Delete)+len(res.Create) > 0 {
		st.containers, err = m.containerTable().List(ctx, store.ListOptions{})
	}
	return err
}

func metaOf(o interface{ GetMeta() *v1.Meta }) *v1.Meta {
	return &v1.Meta{Name: o.GetMeta().GetName(), Namespace: o.GetMeta().GetNamespace()}
}

// jobs runs the CronJobs and returns every Job of the cluster: those the
// Hub knows and those this Manager started and the Hub has not confirmed
// yet (kept in the local store so they run while the Hub is down).
func (m *Manager) jobs(ctx context.Context, st *state, now time.Time) ([]*v1.Job, error) {
	table := m.jobTable()
	local, err := table.List(ctx, store.ListOptions{})
	if err != nil {
		return nil, err
	}
	all := map[string]*v1.Job{}
	for _, j := range st.v.jobs {
		all[nsName(j)] = j
	}
	for _, j := range local {
		if all[nsName(j)] != nil {
			if _, err := table.Delete(ctx, j.GetMeta().GetNamespace(), j.GetMeta().GetName()); err != nil && !errors.Is(err, store.ErrNotFound) {
				return nil, err
			}
			continue
		}
		all[nsName(j)] = j
	}
	for _, cj := range st.v.cronJobs {
		owner := controller.Owner("cronjob", cj.GetMeta().GetName())
		var mine []*v1.Job
		for _, j := range all {
			if j.GetOwner() == owner && j.GetMeta().GetNamespace() == cj.GetMeta().GetNamespace() {
				mine = append(mine, j)
			}
		}
		create, del, s, err := controller.CronJob(cj, mine, now)
		if err != nil {
			m.log.Warn("cronjob", "cronjob", nsName(cj), "err", err)
			continue
		}
		st.statuses[stream.ObjectKey("cron_jobs", cj)] = stream.Wrap(&v1.CronJob{Meta: metaOf(cj), Status: s})
		for _, j := range create {
			if all[nsName(j)] != nil {
				continue
			}
			j.Status = &v1.JobStatus{Cluster: m.cluster()}
			created, err := table.Create(ctx, j, "")
			if err != nil && !errors.Is(err, store.ErrExists) {
				return nil, err
			}
			if err == nil {
				all[nsName(j)] = created
			}
		}
		// Deleting a Job is the Hub's (the user's) call for Jobs it knows;
		// local ones go here, and their containers follow as orphans.
		for _, j := range del {
			delete(all, nsName(j))
			if _, err := table.Delete(ctx, j.GetMeta().GetNamespace(), j.GetMeta().GetName()); err != nil && !errors.Is(err, store.ErrNotFound) {
				return nil, err
			}
		}
	}
	out := make([]*v1.Job, 0, len(all))
	for _, j := range all {
		out = append(out, j)
	}
	return out, nil
}

const nameChars = "abcdefghijklmnopqrstuvwxyz0123456789"

// createContainer names a controller's container "<owner name>-<5 chars>".
func (m *Manager) createContainer(ctx context.Context, c *v1.Container) error {
	_, base := controller.OwnerName(c.GetOwner())
	if c.Status == nil {
		c.Status = &v1.ContainerStatus{}
	}
	c.Status.Cluster, c.Status.Phase = m.cluster(), v1.ContainerPhase_CONTAINER_PHASE_PENDING
	for {
		var b [5]byte
		_, _ = rand.Read(b[:])
		suffix := make([]byte, 5)
		for i := range b {
			suffix[i] = nameChars[int(b[i])%len(nameChars)]
		}
		c.Meta.Name = base + "-" + string(suffix)
		_, err := m.store.Create(ctx, store.Containers, c, "")
		if !errors.Is(err, store.ErrExists) {
			return err
		}
	}
}

// deleteContainer removes a container; its addresses cool down before
// reuse. An evicted container that comes back with its node is not adopted.
func (m *Manager) deleteContainer(ctx context.Context, ns, name string, evicted bool) error {
	obj, err := m.store.Delete(ctx, store.Containers, ns, name)
	if errors.Is(err, store.ErrNotFound) {
		return nil
	}
	if err != nil {
		return err
	}
	if evicted {
		if err := m.store.SetKey(ctx, evictedKey(ns, name), []byte{1}, evictedTTL); err != nil {
			return err
		}
	}
	c := obj.(*v1.Container)
	return m.release(ctx, c)
}

// release puts a container's addresses into cooldown, also in the store
// so a restarted Manager keeps honoring it.
func (m *Manager) release(ctx context.Context, c *v1.Container) error {
	now := m.now()
	for _, s := range []string{c.GetStatus().GetIpv4(), c.GetStatus().GetIpv6()} {
		addr, err := netip.ParseAddr(s)
		if err != nil {
			continue
		}
		m.mu.Lock()
		for _, p := range m.pools {
			p.Release(addr, now)
		}
		m.mu.Unlock()
		until := binary.BigEndian.AppendUint64(nil, uint64(now.Add(ipam.Cooldown).Unix()))
		if err := m.store.SetKey(ctx, "cool/"+addr.String(), until, ipam.Cooldown); err != nil {
			return err
		}
	}
	return nil
}

// place schedules pending containers and gives containers on a node their
// addresses.
func (m *Manager) place(ctx context.Context, st *state) error {
	var nodes []scheduler.Node
	index := map[string]int{}
	for _, n := range st.nodes {
		s := n.GetStatus()
		if s.GetState() != v1.NodeState_NODE_STATE_READY || n.GetUnschedulable() {
			continue
		}
		index[n.GetMeta().GetName()] = len(nodes)
		nodes = append(nodes, scheduler.Node{
			Name: n.GetMeta().GetName(), Labels: n.GetMeta().GetLabels(), RuntimeClasses: s.GetRuntimeClasses(),
			FreeCPU: s.GetCapacity().GetCpuMillis(), FreeMemory: s.GetCapacity().GetMemoryBytes(),
		})
	}
	siblings := map[string]map[string]int{}
	for _, c := range st.containers {
		if i, ok := index[c.GetStatus().GetNode()]; ok {
			nodes[i].FreeCPU -= c.GetSpec().GetResources().GetCpuRequestMillis()
			nodes[i].FreeMemory -= c.GetSpec().GetResources().GetMemoryRequestBytes()
		}
		if c.GetOwner() != "" && c.GetStatus().GetNode() != "" {
			key := c.GetMeta().GetNamespace() + "/" + c.GetOwner()
			if siblings[key] == nil {
				siblings[key] = map[string]int{}
			}
			siblings[key][c.GetStatus().GetNode()]++
		}
	}
	if err := m.usePools(ctx, st); err != nil {
		return err
	}
	table := m.containerTable()
	for i, c := range st.containers {
		ns := st.v.namespaces[c.GetMeta().GetNamespace()]
		next := proto.Clone(c).(*v1.Container)
		s := next.Status
		if s == nil {
			s = &v1.ContainerStatus{Cluster: m.cluster()}
			next.Status = s
		}
		if s.Node == "" && ns != nil {
			key := c.GetMeta().GetNamespace() + "/" + c.GetOwner()
			i, err := scheduler.Pick(nodes, scheduler.Request{
				CPU: c.GetSpec().GetResources().GetCpuRequestMillis(), Memory: c.GetSpec().GetResources().GetMemoryRequestBytes(),
				NodeSelector: c.GetPlacement().GetNodeSelector(), RuntimeClass: ns.GetRuntimeClass(), Siblings: siblings[key],
			})
			if err != nil {
				s.Phase, s.Message = v1.ContainerPhase_CONTAINER_PHASE_PENDING, err.Error()
			} else {
				s.Node, s.Phase, s.Message = nodes[i].Name, v1.ContainerPhase_CONTAINER_PHASE_CREATING, ""
				nodes[i].FreeCPU -= c.GetSpec().GetResources().GetCpuRequestMillis()
				nodes[i].FreeMemory -= c.GetSpec().GetResources().GetMemoryRequestBytes()
				if c.GetOwner() != "" {
					if siblings[key] == nil {
						siblings[key] = map[string]int{}
					}
					siblings[key][s.Node]++
				}
			}
		}
		if s.Node != "" && s.Ipv4 == "" && !c.GetSpec().GetHostNetwork() && ns != nil {
			v4, err4 := m.allocate(ctx, st, ns, 4, nsName(c))
			v6, err6 := m.allocate(ctx, st, ns, 6, nsName(c))
			if err := errors.Join(err4, err6); err != nil {
				// Retried next pass; the Hub may be down with every block full.
				m.release(ctx, &v1.Container{Status: &v1.ContainerStatus{Ipv4: addrString(v4), Ipv6: addrString(v6)}})
				s.Message = err.Error()
			} else {
				s.Ipv4, s.Ipv6, s.Message = v4.String(), v6.String(), ""
			}
		}
		if proto.Equal(next, c) {
			continue
		}
		updated, err := table.Update(ctx, next)
		if errors.Is(err, store.ErrConflict) || errors.Is(err, store.ErrNotFound) {
			continue // changed meanwhile; the next pass sees it
		}
		if err != nil {
			return err
		}
		st.containers[i] = updated
	}
	return nil
}

// usePools makes the allocators match the blocks and the containers.
func (m *Manager) usePools(ctx context.Context, st *state) error {
	cool, err := m.store.ListKeys(ctx, "cool/")
	if err != nil {
		return err
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	nsID := map[string]uint32{}
	for _, ns := range st.v.namespaces {
		nsID[ns.GetMeta().GetName()] = ns.GetNamespaceId()
	}
	for _, b := range st.v.blocks {
		p, err := netip.ParsePrefix(b.GetCidr())
		if err != nil || b.GetCluster() != m.cluster() {
			continue
		}
		m.pool(b.GetNamespaceId(), family(p.Addr()), cool).AddBlock(p)
	}
	for _, c := range st.containers {
		for _, s := range []string{c.GetStatus().GetIpv4(), c.GetStatus().GetIpv6()} {
			if a, err := netip.ParseAddr(s); err == nil {
				m.pool(nsID[c.GetMeta().GetNamespace()], family(a), cool).Use(a, nsName(c))
			}
		}
	}
	return nil
}

// pool returns the allocator of a namespace and family; a new one starts
// with the cooldowns kept in the store. Callers hold m.mu.
func (m *Manager) pool(nsID uint32, fam int, cool map[string][]byte) *ipam.Allocator {
	k := poolKey{nsID, fam}
	if p := m.pools[k]; p != nil {
		return p
	}
	p := ipam.NewAllocator()
	for key, until := range cool {
		if a, err := netip.ParseAddr(key[len("cool/"):]); err == nil && family(a) == fam && len(until) == 8 {
			p.Cool(a, time.Unix(int64(binary.BigEndian.Uint64(until)), 0))
		}
	}
	m.pools[k] = p
	return p
}

func family(a netip.Addr) int {
	if a.Is4() {
		return 4
	}
	return 6
}

// allocate takes an address, asking the Hub for a block when none is free.
func (m *Manager) allocate(ctx context.Context, st *state, ns *v1.Namespace, fam int, owner string) (netip.Addr, error) {
	for attempt := 0; ; attempt++ {
		m.mu.Lock()
		addr, err := m.pool(ns.GetNamespaceId(), fam, nil).Allocate(owner, m.now())
		m.mu.Unlock()
		if !errors.Is(err, ipam.ErrExhausted) || attempt > 0 {
			return addr, err
		}
		b, err := m.allocateBlock(ctx, ns.GetNamespaceId(), fam)
		if err != nil {
			return netip.Addr{}, err
		}
		st.v.blocks = append(st.v.blocks, b)
		m.mu.Lock()
		m.pool(ns.GetNamespaceId(), fam, nil).AddBlock(netip.MustParsePrefix(b.GetCidr()))
		m.mu.Unlock()
	}
}
