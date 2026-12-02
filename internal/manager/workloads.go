package manager

import (
	"context"
	"errors"
	"fmt"
	"sync"

	"connectrpc.com/connect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

// workloadConn is the open stream of one system workload instance.
type workloadConn struct {
	name  string
	kinds []string
	feed  *stream.Feed
	out   chan *v1.WorkloadUpdate
	// ready closes once the feed holds what the workload subscribed to.
	ready     chan struct{}
	readyOnce sync.Once
}

// Subscribe serves a system workload: it names the kinds it needs first,
// then gets a snapshot and changes, and may ask for its certificate.
func (s managerService) Subscribe(ctx context.Context, bidi *connect.BidiStream[v1.WorkloadMessage, v1.WorkloadUpdate]) error {
	m := s.m
	p := auth.From(ctx)
	if p.Type != v1.SubjectType_SUBJECT_TYPE_WORKLOAD {
		return connect.NewError(connect.CodePermissionDenied, errors.New("only system workloads subscribe"))
	}
	if ok, _ := m.isLeader(); !ok {
		return m.notLeader()
	}
	first, err := bidi.Receive()
	if err != nil {
		return err
	}
	sub := first.GetSubscribe()
	if sub == nil {
		return connect.NewError(connect.CodeInvalidArgument, errors.New("the first message must be subscribe"))
	}
	for _, k := range sub.GetKinds() {
		if workloadKinds[k] != p.Name {
			return connect.NewError(connect.CodePermissionDenied, fmt.Errorf("%s may not subscribe to %q", p.Name, k))
		}
	}
	ctx, cancel := context.WithCancel(ctx)
	// The handler must outlive its writer: the stream is closed on return.
	var writer sync.WaitGroup
	defer writer.Wait()
	defer cancel()
	w := &workloadConn{name: p.Name, kinds: sub.GetKinds(), feed: stream.NewFeed(), out: make(chan *v1.WorkloadUpdate, 8), ready: make(chan struct{})}
	m.mu.Lock()
	m.workloads[w] = struct{}{}
	m.mu.Unlock()
	defer func() {
		m.mu.Lock()
		delete(m.workloads, w)
		m.mu.Unlock()
	}()
	m.trigger()
	writer.Go(func() { m.serveWorkload(ctx, cancel, w, bidi) })

	for {
		msg, err := bidi.Receive()
		if err != nil {
			if ctx.Err() != nil {
				return nil
			}
			return err
		}
		switch msg := msg.Msg.(type) {
		case *v1.WorkloadMessage_CsrPem:
			res, err := m.hub.IssueCertificate(ctx, connect.NewRequest(&v1.IssueCertificateRequest{CsrPem: msg.CsrPem, Workload: w.name}))
			if err != nil {
				return err
			}
			select {
			case w.out <- &v1.WorkloadUpdate{Msg: &v1.WorkloadUpdate_CertPem{CertPem: res.Msg.GetCertPem()}}:
			case <-ctx.Done():
				return nil
			}
		default:
			return connect.NewError(connect.CodeUnimplemented, fmt.Errorf("unsupported message %T", msg))
		}
	}
}

func (m *Manager) serveWorkload(ctx context.Context, cancel context.CancelFunc, w *workloadConn, bidi *connect.BidiStream[v1.WorkloadMessage, v1.WorkloadUpdate]) {
	defer cancel()
	changes := make(chan *v1.Changes)
	go func() {
		select {
		case <-ctx.Done():
			return
		case <-w.ready:
		}
		_ = w.feed.Serve(ctx, func(c *v1.Changes) error {
			select {
			case changes <- c:
				return nil
			case <-ctx.Done():
				return ctx.Err()
			}
		})
	}()
	for {
		var msg *v1.WorkloadUpdate
		select {
		case <-ctx.Done():
			return
		case c := <-changes:
			msg = &v1.WorkloadUpdate{Msg: &v1.WorkloadUpdate_Changes{Changes: c}}
		case msg = <-w.out:
		}
		if bidi.Send(msg) != nil {
			return
		}
	}
}
