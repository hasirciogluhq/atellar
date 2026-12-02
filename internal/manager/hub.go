package manager

import (
	"context"
	"errors"
	"time"

	"connectrpc.com/connect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
	"github.com/hasirciogluhq/atellar/internal/stream"
	"github.com/hasirciogluhq/atellar/internal/version"
)

const (
	reportEvery = 10 * time.Second
	maxBackoff  = 30 * time.Second
)

// hubLoop keeps the stream to the Hub open. Losing it pauses only what
// needs the Hub; the cluster keeps running on the last known state.
func (m *Manager) hubLoop(ctx context.Context) {
	backoff := time.Second
	for ctx.Err() == nil {
		start := m.now()
		err := m.syncHub(ctx)
		if ctx.Err() != nil {
			return
		}
		m.log.Warn("hub stream ended", "err", err)
		if m.now().Sub(start) > maxBackoff {
			backoff = time.Second
		}
		select {
		case <-ctx.Done():
			return
		case <-time.After(backoff):
		}
		backoff = min(2*backoff, maxBackoff)
	}
}

func (m *Manager) syncHub(ctx context.Context) error {
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()
	bidi := m.hub.Sync(ctx)
	defer func() { _ = bidi.CloseRequest() }()
	m.mu.Lock()
	m.mirror.Reset()
	m.mu.Unlock()

	// One writer: the stream is not safe for concurrent sends.
	state := make(chan *v1.Changes)
	go func() {
		select {
		case <-ctx.Done():
			return
		case <-m.upReady:
		}
		_ = m.up.Serve(ctx, func(c *v1.Changes) error {
			select {
			case state <- c:
				return nil
			case <-ctx.Done():
				return ctx.Err()
			}
		})
	}()
	go func() {
		defer cancel()
		report := &v1.ManagerMessage{Msg: &v1.ManagerMessage_Report{Report: &v1.ClusterReport{Version: version.Version}}}
		if bidi.Send(report) != nil {
			return
		}
		tick := time.NewTicker(reportEvery)
		defer tick.Stop()
		for {
			var msg *v1.ManagerMessage
			select {
			case <-ctx.Done():
				return
			case c := <-state:
				msg = &v1.ManagerMessage{Msg: &v1.ManagerMessage_State{State: c}}
			case msg = <-m.hubOut:
			case <-tick.C:
				msg = report
			}
			if bidi.Send(msg) != nil {
				return
			}
		}
	}()

	for {
		u, err := bidi.Receive()
		if err != nil {
			return err
		}
		switch msg := u.Msg.(type) {
		case *v1.HubUpdate_Changes:
			var revoked []string
			m.mu.Lock()
			updates := m.mirror.Apply(msg.Changes)
			for _, u := range updates {
				if n, ok := stream.Unwrap(u.Old).(*v1.Node); ok && u.Put == nil && n.GetCluster() == m.cluster() {
					revoked = append(revoked, n.GetMeta().GetName())
				}
			}
			first := m.mirror.Synced() && !m.hubSynced
			if first {
				m.hubSynced = true
			}
			m.mu.Unlock()
			if first {
				m.log.Info("hub state synced")
				// Nodes deleted in the Hub while this Manager was away.
				nodes, err := m.nodeTable().List(ctx, store.ListOptions{})
				if err != nil {
					return err
				}
				m.mu.Lock()
				for _, n := range nodes {
					if _, ok := m.mirror.Items()[stream.ObjectKey("nodes", n)]; !ok {
						revoked = append(revoked, n.GetMeta().GetName())
					}
				}
				m.mu.Unlock()
			}
			for _, name := range revoked {
				if err := m.revokeNode(ctx, name); err != nil {
					return err
				}
			}
			if len(updates) > 0 || first {
				m.trigger()
			}
		case *v1.HubUpdate_Log:
			m.routeLog(msg.Log)
		case *v1.HubUpdate_DeleteContainer:
			// A user deleted a workload container; its controller replaces it.
			c := msg.DeleteContainer
			if err := m.deleteContainer(ctx, c.GetNamespace(), c.GetName(), false); err != nil {
				m.log.Warn("delete container", "container", c.GetNamespace()+"/"+c.GetName(), "err", err)
			}
		}
	}
}

// revokeNode drops a node deleted in the Hub: its token stops working
// (nodeKnown), its stream ends and its containers go.
func (m *Manager) revokeNode(ctx context.Context, name string) error {
	m.log.Info("node removed by the Hub", "node", name)
	if _, err := m.store.Delete(ctx, store.Nodes, "", name); err != nil && !errors.Is(err, store.ErrNotFound) {
		return err
	}
	m.mu.Lock()
	if c := m.agents[name]; c != nil {
		c.cancel()
	}
	m.mu.Unlock()
	cs, err := m.containerTable().List(ctx, store.ListOptions{Fields: map[string]string{"node": name}})
	if err != nil {
		return err
	}
	for _, c := range cs {
		if err := m.deleteContainer(ctx, c.GetMeta().GetNamespace(), c.GetMeta().GetName(), true); err != nil {
			return err
		}
	}
	return nil
}

// toHub queues a message for the Hub; it is dropped while the Hub is
// unreachable (events, flows and logs are best effort).
func (m *Manager) toHub(msg *v1.ManagerMessage) {
	select {
	case m.hubOut <- msg:
	default:
	}
}

// routeLog forwards a log request to the agent of the container's node and
// remembers the route for the lines and the cancel coming later.
func (m *Manager) routeLog(r *v1.LogRequest) {
	m.mu.Lock()
	node, known := m.logRoutes[r.GetId()]
	if r.GetCancel() {
		delete(m.logRoutes, r.GetId())
	}
	m.mu.Unlock()
	if !known && !r.GetCancel() {
		c, err := m.containerTable().Get(context.Background(), r.GetNamespace(), r.GetName())
		if err != nil {
			m.logFailed(r.GetId(), "container is not known to its Manager")
			return
		}
		node = c.GetStatus().GetNode()
		m.mu.Lock()
		m.logRoutes[r.GetId()] = node
		m.mu.Unlock()
	}
	if node == "" {
		return
	}
	if !m.sendToAgent(node, &v1.AgentUpdate{Msg: &v1.AgentUpdate_Log{Log: r}}) && !r.GetCancel() {
		m.logFailed(r.GetId(), "node "+node+" is not connected")
	}
}

func (m *Manager) logFailed(id, reason string) {
	m.toHub(&v1.ManagerMessage{Msg: &v1.ManagerMessage_Log{Log: &v1.LogData{Id: id, Error: reason, Done: true}}})
}

// allocateBlock asks the Hub for another address block.
func (m *Manager) allocateBlock(ctx context.Context, namespaceID uint32, family int) (*v1.IPBlock, error) {
	ctx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	res, err := m.hub.AllocateBlock(ctx, connect.NewRequest(&v1.AllocateBlockRequest{NamespaceId: namespaceID, Family: int32(family)}))
	if err != nil {
		return nil, errors.Join(errors.New("allocate address block"), err)
	}
	return res.Msg, nil
}
