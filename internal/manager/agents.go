package manager

import (
	"context"
	"errors"
	"net/netip"
	"slices"
	"sync"
	"time"

	"connectrpc.com/connect"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/manager/topology"
	"github.com/hasirciogluhq/atellar/internal/store"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

// heartbeatWrite limits how often a heartbeat alone is written to the store;
// node states use the in-memory heartbeat.
const heartbeatWrite = time.Minute

// agentConn is the open stream of one node's agent.
type agentConn struct {
	node     string
	observed netip.Addr
	feed     *stream.Feed
	out      chan *v1.AgentUpdate
	cancel   context.CancelFunc
	// state mirrors the agent's state stream; only the receive loop uses it.
	state *stream.Mirror
	// ready closes once the feed holds the node's desired state.
	ready     chan struct{}
	readyOnce sync.Once
}

// managerService implements atellarv1connect.ManagerServiceHandler.
type managerService struct{ m *Manager }

// RegisterNode joins a node: the Hub checks the join token and issues the
// node's identity; the Manager only relays.
func (s managerService) RegisterNode(ctx context.Context, req *connect.Request[v1.RegisterNodeRequest]) (*connect.Response[v1.RegisterNodeResponse], error) {
	m := s.m
	if ok, _ := m.isLeader(); !ok {
		return nil, m.notLeader()
	}
	res, err := m.hub.RegisterNode(ctx, connect.NewRequest(req.Msg))
	if err != nil {
		return nil, err
	}
	m.mu.Lock()
	if m.joined != nil {
		m.joined[res.Msg.GetNode()] = true
	}
	m.mu.Unlock()
	node := &v1.Node{
		Meta:    &v1.Meta{Name: res.Msg.GetNode(), Labels: req.Msg.GetLabels()},
		Cluster: res.Msg.GetCluster(),
		Status: &v1.NodeStatus{
			State: v1.NodeState_NODE_STATE_NOT_READY, BackboneIp: res.Msg.GetBackboneIp(),
			WireguardPublicKey: req.Msg.GetWireguardPublicKey(),
		},
	}
	if _, err := m.store.Create(ctx, store.Nodes, node, ""); err != nil && !errors.Is(err, store.ErrExists) {
		return nil, err
	}
	m.log.Info("node joined", "node", node.GetMeta().GetName())
	return res, nil
}

func (s managerService) RenewNode(ctx context.Context, req *connect.Request[v1.RenewNodeRequest]) (*connect.Response[v1.RenewNodeResponse], error) {
	p := auth.From(ctx)
	if p.Type != v1.SubjectType_SUBJECT_TYPE_NODE || req.Msg.GetNode() != p.Name {
		return nil, connect.NewError(connect.CodePermissionDenied, errors.New("a node renews only itself"))
	}
	return s.m.hub.RenewNode(ctx, connect.NewRequest(req.Msg))
}

func (s managerService) Sync(ctx context.Context, bidi *connect.BidiStream[v1.AgentMessage, v1.AgentUpdate]) error {
	m := s.m
	p := auth.From(ctx)
	if p.Type != v1.SubjectType_SUBJECT_TYPE_NODE {
		return connect.NewError(connect.CodePermissionDenied, errors.New("only nodes sync"))
	}
	if ok, _ := m.isLeader(); !ok {
		return m.notLeader()
	}
	ctx, cancel := context.WithCancel(ctx)
	// The handler must outlive its writer: the stream is closed on return.
	var writer sync.WaitGroup
	defer writer.Wait()
	defer cancel()
	conn := &agentConn{node: p.Name, feed: stream.NewFeed(), out: make(chan *v1.AgentUpdate, 64), cancel: cancel, state: stream.NewMirror(), ready: make(chan struct{})}
	if ap, err := netip.ParseAddrPort(bidi.Peer().Addr); err == nil {
		conn.observed = ap.Addr().Unmap()
	}
	m.mu.Lock()
	if old := m.agents[conn.node]; old != nil {
		old.cancel()
	}
	m.agents[conn.node] = conn
	m.mu.Unlock()
	defer func() {
		m.mu.Lock()
		if m.agents[conn.node] == conn {
			delete(m.agents, conn.node)
		}
		m.mu.Unlock()
	}()
	m.log.Info("agent connected", "node", conn.node, "from", conn.observed)

	started := false
	for {
		msg, err := bidi.Receive()
		if err != nil {
			if ctx.Err() != nil {
				return nil
			}
			return err
		}
		m.handleAgent(ctx, conn, msg)
		// Desired state only goes out after the agent's first full report,
		// so containers a restarted Manager did not know are adopted rather
		// than removed.
		if !started && conn.state.Synced() {
			started = true
			writer.Go(func() { m.serveAgent(ctx, conn, bidi) })
			m.trigger()
		}
	}
}

func (m *Manager) serveAgent(ctx context.Context, conn *agentConn, bidi *connect.BidiStream[v1.AgentMessage, v1.AgentUpdate]) {
	defer conn.cancel()
	select {
	case <-ctx.Done():
		return
	case <-conn.ready:
	}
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
	for {
		var msg *v1.AgentUpdate
		select {
		case <-ctx.Done():
			return
		case c := <-changes:
			msg = &v1.AgentUpdate{Msg: &v1.AgentUpdate_Changes{Changes: c}}
		case msg = <-conn.out:
		}
		if bidi.Send(msg) != nil {
			return
		}
	}
}

func (m *Manager) sendToAgent(node string, msg *v1.AgentUpdate) bool {
	m.mu.Lock()
	conn := m.agents[node]
	m.mu.Unlock()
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

func (m *Manager) handleAgent(ctx context.Context, conn *agentConn, msg *v1.AgentMessage) {
	switch a := msg.Msg.(type) {
	case *v1.AgentMessage_State:
		for _, u := range conn.state.Apply(a.State) {
			if u.Put == nil {
				continue
			}
			var err error
			switch o := stream.Unwrap(u.Put).(type) {
			case *v1.Node:
				err = m.nodeReport(ctx, conn, o.GetStatus())
			case *v1.Container:
				err = m.containerReport(ctx, conn.node, o)
			}
			if err != nil {
				m.log.Warn("agent state", "node", conn.node, "key", u.Key, "err", err)
			}
		}
	case *v1.AgentMessage_PeerHealth:
		m.peerHealth(conn.node, a.PeerHealth)
	case *v1.AgentMessage_Event:
		a.Event.Cluster = m.cluster()
		m.toHub(&v1.ManagerMessage{Msg: &v1.ManagerMessage_Event{Event: a.Event}})
	case *v1.AgentMessage_Flows:
		m.toHub(&v1.ManagerMessage{Msg: &v1.ManagerMessage_Flows{Flows: a.Flows}})
	case *v1.AgentMessage_Log:
		if a.Log.GetDone() {
			m.mu.Lock()
			delete(m.logRoutes, a.Log.GetId())
			m.mu.Unlock()
		}
		m.toHub(&v1.ManagerMessage{Msg: &v1.ManagerMessage_Log{Log: a.Log}})
	}
}

// nodeReport merges what the agent knows about its node; state, backbone
// IP and reachability are the Manager's.
func (m *Manager) nodeReport(ctx context.Context, conn *agentConn, r *v1.NodeStatus) error {
	now := m.now()
	m.mu.Lock()
	m.heartbeat[conn.node] = now
	public := m.public[conn.node]
	var nat []string
	for k, ep := range m.observed {
		if k[1] == conn.node && !slices.Contains(nat, ep.String()) {
			nat = append(nat, ep.String())
		}
	}
	m.mu.Unlock()
	slices.Sort(nat)
	_, err := m.nodeTable().Mutate(ctx, "", conn.node, func(n *v1.Node) bool {
		old := n.GetStatus()
		st := proto.Clone(r).(*v1.NodeStatus)
		st.State, st.BackboneIp, st.Allocated, st.LastHeartbeat = old.GetState(), old.GetBackboneIp(), old.GetAllocated(), old.GetLastHeartbeat()
		st.ObservedIp = addrString(conn.observed)
		st.PublicIp, st.NatEndpoints = addrString(public), nat
		stale := now.Sub(old.GetLastHeartbeat().AsTime()) > heartbeatWrite
		if !stale && proto.Equal(st, old) {
			return false
		}
		if stale {
			st.LastHeartbeat = timestamppb.New(now)
		}
		n.Status = st
		return true
	})
	return err
}

func addrString(a netip.Addr) string {
	if !a.IsValid() {
		return ""
	}
	return a.String()
}

// containerReport stores a container's runtime status. A container the
// Manager does not know is adopted (the Manager may have restarted on an
// empty store) unless it was evicted from a lost node; one the Manager
// placed on another node was replaced and is left for the agent to remove.
func (m *Manager) containerReport(ctx context.Context, node string, c *v1.Container) error {
	table := m.containerTable()
	ns, name := c.GetMeta().GetNamespace(), c.GetMeta().GetName()
	_, err := table.Mutate(ctx, ns, name, func(old *v1.Container) bool {
		if old.GetStatus().GetNode() != node {
			return false
		}
		st := proto.Clone(c.GetStatus()).(*v1.ContainerStatus)
		st.Cluster, st.Node, st.Ipv4, st.Ipv6 = old.GetStatus().GetCluster(), node, old.GetStatus().GetIpv4(), old.GetStatus().GetIpv6()
		if proto.Equal(st, old.GetStatus()) {
			return false
		}
		old.Status = st
		return true
	})
	if !errors.Is(err, store.ErrNotFound) {
		return err
	}
	if evicted, _ := m.store.ListKeys(ctx, evictedKey(ns, name)); len(evicted) > 0 {
		return nil
	}
	adopted := proto.Clone(c).(*v1.Container)
	adopted.Meta = &v1.Meta{Name: name, Namespace: ns, Labels: c.GetMeta().GetLabels()}
	adopted.Status.Cluster, adopted.Status.Node = m.cluster(), node
	if _, err := table.Create(ctx, adopted, ""); err != nil && !errors.Is(err, store.ErrExists) {
		return err
	}
	m.log.Info("adopted container", "container", ns+"/"+name, "node", node)
	return nil
}

func evictedKey(ns, name string) string { return "evicted/" + ns + "/" + name }

// peerHealth records what a node sees of its peers.
func (m *Manager) peerHealth(node string, ph *v1.PeerHealth) {
	now := m.now()
	changed := false
	m.mu.Lock()
	defer func() {
		m.mu.Unlock()
		if changed {
			m.trigger()
		}
	}()
	for _, p := range ph.GetPeers() {
		key := [2]string{node, p.GetNode()}
		h := topology.Health{Up: p.GetUp(), RTT: time.Duration(p.GetRttMicros()) * time.Microsecond}
		changed = changed || m.health[key].Up != h.Up
		m.health[key] = h
		if h.Up {
			m.peerSeen[p.GetNode()] = now
		}
		// Agents report it for direct WireGuard paths only; without one the
		// old observation is stale.
		ep, err := netip.ParseAddrPort(p.GetObservedEndpoint())
		if old, ok := m.observed[key]; err != nil && ok {
			delete(m.observed, key)
			changed = true
		} else if err == nil && old != ep {
			m.observed[key] = ep
			changed = true
		}
		for _, r := range p.GetReachable() {
			if ap, err := netip.ParseAddrPort(r); err == nil && m.reach[key] != ap.Addr() {
				m.reach[key] = ap.Addr()
				changed = true
			}
		}
	}
}
