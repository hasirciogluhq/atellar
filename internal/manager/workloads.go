package manager

import (
	"context"
	"errors"
	"fmt"
	"sync"
	"time"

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
// then gets a snapshot and changes, and may ask for its certificate. The
// ingress also runs ACME through it: leases, challenges and certificates
// go to the Hub and come back to every ingress through the feeds.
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
		if _, csr := msg.Msg.(*v1.WorkloadMessage_CsrPem); !csr && w.name != "ingress" {
			return connect.NewError(connect.CodePermissionDenied, fmt.Errorf("%s may only request its certificate", w.name))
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
		case *v1.WorkloadMessage_AcquireLease:
			var granted bool
			m.forwardACME(ctx, "acquire lease", func(ctx context.Context) error {
				res, err := m.hub.AcquireAcmeLease(ctx, connect.NewRequest(&v1.AcquireAcmeLeaseRequest{Host: msg.AcquireLease, Node: sub.GetNode()}))
				granted = err == nil && res.Msg.GetGranted()
				return err
			})
			if !granted {
				continue
			}
			select {
			case w.out <- &v1.WorkloadUpdate{Msg: &v1.WorkloadUpdate_Lease{Lease: msg.AcquireLease}}:
			case <-ctx.Done():
				return nil
			}
		case *v1.WorkloadMessage_AcmeChallenge:
			m.forwardACME(ctx, "put challenge", func(ctx context.Context) error {
				_, err := m.hub.PutAcmeChallenge(ctx, connect.NewRequest(msg.AcmeChallenge))
				return err
			})
		case *v1.WorkloadMessage_DeleteAcmeChallenge:
			m.forwardACME(ctx, "delete challenge", func(ctx context.Context) error {
				_, err := m.hub.DeleteAcmeChallenge(ctx, connect.NewRequest(&v1.DeleteAcmeChallengeRequest{Token: msg.DeleteAcmeChallenge}))
				return err
			})
		case *v1.WorkloadMessage_Certificate:
			m.forwardACME(ctx, "put certificate", func(ctx context.Context) error {
				_, err := m.hub.PutCertificate(ctx, connect.NewRequest(msg.Certificate))
				return err
			})
		default:
			return connect.NewError(connect.CodeUnimplemented, fmt.Errorf("unsupported message %T", msg))
		}
	}
}

// forwardACME makes one ACME call of the ingress to the Hub. A failure
// only logs: the ingress sees the outcome in its feed (or gets no lease)
// and retries.
func (m *Manager) forwardACME(ctx context.Context, what string, call func(context.Context) error) {
	ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	if err := call(ctx); err != nil {
		m.log.Warn("ingress acme: "+what, "err", err)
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
