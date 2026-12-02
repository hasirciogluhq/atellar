package hub

import (
	"context"
	"sync"
	"testing"
	"time"

	"connectrpc.com/connect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/api/atellar/v1/atellarv1connect"
	"github.com/hasirciogluhq/atellar/internal/store"
	"github.com/hasirciogluhq/atellar/internal/store/memory"
)

// TestReplicas runs two Hubs on one store with a Manager streaming to the
// first: logs, Manager messages and flows reach it through the second.
func TestReplicas(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	s := memory.New()
	a, b := newTestHubOn(t, s), newTestHubOn(t, s)

	tok, err := atellarv1connect.NewJoinTokenServiceClient(a.client, a.url, a.opts(adminToken)).CreateJoinToken(ctx, connect.NewRequest(&v1.CreateJoinTokenRequest{
		JoinToken: &v1.JoinToken{Kind: v1.JoinTokenKind_JOIN_TOKEN_KIND_MANAGER, Cluster: "eu"},
	}))
	if err != nil {
		t.Fatal(err)
	}
	reg, err := atellarv1connect.NewHubServiceClient(a.client, a.url).RegisterManager(ctx, connect.NewRequest(&v1.RegisterManagerRequest{Token: tok.Msg.GetSecret(), CsrPem: csr(t)}))
	if err != nil {
		t.Fatal(err)
	}
	c := &v1.Container{
		Meta:   &v1.Meta{Name: "api-1", Namespace: "default"},
		Owner:  "deployment/api",
		Spec:   &v1.ContainerSpec{Image: "nginx"},
		Status: &v1.ContainerStatus{Cluster: "eu"},
	}
	if _, err := s.Create(ctx, store.Containers, c, ""); err != nil {
		t.Fatal(err)
	}

	// The fake Manager answers log requests and reports deletions. Its
	// stream is closed when the test ends (after the flow sender stopped),
	// before the servers close, which wait for open streams.
	ms := atellarv1connect.NewHubServiceClient(a.client, a.url, a.opts(reg.Msg.GetApiKey())).Sync(ctx)
	var senders sync.WaitGroup
	defer func() {
		cancel()
		senders.Wait()
		_ = ms.CloseRequest()
	}()
	if err := ms.Send(&v1.ManagerMessage{Msg: &v1.ManagerMessage_Report{Report: &v1.ClusterReport{Version: "test"}}}); err != nil {
		t.Fatal(err)
	}
	gone := make(chan string, 1)
	go func() {
		for {
			u, err := ms.Receive()
			if err != nil {
				return
			}
			switch m := u.Msg.(type) {
			case *v1.HubUpdate_Log:
				if !m.Log.GetCancel() {
					_ = ms.Send(&v1.ManagerMessage{Msg: &v1.ManagerMessage_Log{Log: &v1.LogData{
						Id: m.Log.GetId(), Lines: []*v1.LogLine{{Text: "hello"}}, Done: true,
					}}})
				}
			case *v1.HubUpdate_DeleteContainer:
				gone <- m.DeleteContainer.GetName()
			}
		}
	}()
	until(t, "first Hub holds eu", func() bool { return a.h.holds("eu") && b.h.holder(ctx, "eu") == a.h.cfg.Advertise })

	logs, err := atellarv1connect.NewContainerServiceClient(b.client, b.url, b.opts(adminToken)).Logs(ctx, connect.NewRequest(&v1.LogsRequest{Namespace: "default", Name: "api-1"}))
	if err != nil {
		t.Fatal(err)
	}
	if !logs.Receive() || logs.Msg().GetText() != "hello" {
		t.Fatalf("logs through the second Hub: %v, %v", logs.Msg(), logs.Err())
	}
	logs.Close()

	if _, err := atellarv1connect.NewContainerServiceClient(b.client, b.url, b.opts(adminToken)).DeleteContainer(ctx, connect.NewRequest(&v1.DeleteRequest{Namespace: "default", Name: "api-1"})); err != nil {
		t.Fatal(err)
	}
	select {
	case name := <-gone:
		if name != "api-1" {
			t.Fatalf("manager told to delete %q", name)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("delete did not reach the Manager through the second Hub")
	}

	// The second Hub's watch of the first starts asynchronously, and the
	// call returns with the first flow: keep sending.
	senders.Go(func() {
		for ctx.Err() == nil {
			_ = ms.Send(&v1.ManagerMessage{Msg: &v1.ManagerMessage_Flows{Flows: &v1.FlowBatch{Flows: []*v1.Flow{{Cluster: "eu", Node: "n1"}}}}})
			time.Sleep(50 * time.Millisecond)
		}
	})
	watch, err := atellarv1connect.NewFlowServiceClient(b.client, b.url, b.opts(adminToken)).WatchFlows(ctx, connect.NewRequest(&v1.FlowsRequest{}))
	if err != nil {
		t.Fatal(err)
	}
	defer watch.Close()
	if !watch.Receive() || watch.Msg().GetNode() != "n1" {
		t.Fatalf("flows through the second Hub: %v", watch.Err())
	}

	if _, err := atellarv1connect.NewHubServiceClient(b.client, b.url, b.opts(reg.Msg.GetApiKey())).Relay(ctx, connect.NewRequest(&v1.RelayRequest{Cluster: "eu"})); connect.CodeOf(err) != connect.CodePermissionDenied {
		t.Fatalf("a Manager calling Relay: %v", err)
	}
}

func until(t *testing.T, what string, ok func() bool) {
	t.Helper()
	for deadline := time.Now().Add(5 * time.Second); !ok(); {
		if time.Now().After(deadline) {
			t.Fatalf("timed out: %s", what)
		}
		time.Sleep(10 * time.Millisecond)
	}
}
