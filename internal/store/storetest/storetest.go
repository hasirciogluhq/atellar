// Package storetest is the conformance suite every store.Store passes.
package storetest

import (
	"context"
	"errors"
	"fmt"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/reflect/protoreflect"
	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// eventTimeout bounds the wait for an event; stores may deliver
// asynchronously (postgres goes through LISTEN).
const eventTimeout = 5 * time.Second

// Run checks the store.Store contract. newStore returns an empty store; Run
// closes it.
func Run(t *testing.T, newStore func(t *testing.T) store.Store) {
	tests := []struct {
		name string
		fn   func(t *testing.T, s store.Store)
	}{
		{"EveryKind", testEveryKind},
		{"Create", testCreate},
		{"RequestID", testRequestID},
		{"Get", testGet},
		{"List", testList},
		{"Update", testUpdate},
		{"Delete", testDelete},
		{"Subscribe", testSubscribe},
		{"Watch", testWatch},
		{"Next", testNext},
		{"Keys", testKeys},
		{"Lease", testLease},
		{"Audit", testAudit},
		{"Flows", testFlows},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			s := newStore(t)
			t.Cleanup(s.Close)
			tc.fn(t, s)
		})
	}
}

// must is called as must(f())(t), since Go cannot pass f's two results next
// to t.
func must[T any](v T, err error) func(t *testing.T) T {
	return func(t *testing.T) T {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
		return v
	}
}

func wantErr(t *testing.T, err, want error) {
	t.Helper()
	if !errors.Is(err, want) {
		t.Fatalf("got error %v, want %v", err, want)
	}
}

func wantEqual(t *testing.T, got, want proto.Message) {
	t.Helper()
	if !proto.Equal(got, want) {
		t.Fatalf("got  %v\nwant %v", got, want)
	}
}

func meta(namespace, name string, labels map[string]string) *v1.Meta {
	return &v1.Meta{Namespace: namespace, Name: name, Labels: labels}
}

func container(namespace, name, node string, phase v1.ContainerPhase, labels map[string]string) *v1.Container {
	return &v1.Container{
		Meta:   meta(namespace, name, labels),
		Spec:   &v1.ContainerSpec{Image: "nginx"},
		Status: &v1.ContainerStatus{Node: node, Phase: phase},
	}
}

// newObject builds an object of any kind with only its meta set.
func newObject(k *store.Kind, namespace, name string) store.Object {
	obj := k.New()
	m := obj.ProtoReflect()
	m.Set(m.Descriptor().Fields().ByName("meta"), protoreflect.ValueOfMessage(meta(namespace, name, nil).ProtoReflect()))
	return obj
}

func names(objs []store.Object) []string {
	out := make([]string, len(objs))
	for i, o := range objs {
		out[i] = o.GetMeta().GetNamespace() + "/" + o.GetMeta().GetName()
	}
	return out
}

func nextEvent(t *testing.T, ch <-chan store.Event) store.Event {
	t.Helper()
	select {
	case e, ok := <-ch:
		if !ok {
			t.Fatal("event channel closed")
		}
		return e
	case <-time.After(eventTimeout):
		t.Fatal("no event")
		return store.Event{}
	}
}

func wantEvent(t *testing.T, ch <-chan store.Event, typ v1.EventType, k *store.Kind, obj store.Object) store.Event {
	t.Helper()
	e := nextEvent(t, ch)
	if e.Type != typ || e.Kind != k {
		t.Fatalf("got %v event of %s, want %v of %s", e.Type, e.Kind.Table, typ, k.Table)
	}
	if obj != nil || e.Object != nil {
		wantEqual(t, e.Object, obj)
	}
	return e
}

// testEveryKind runs every kind through its whole life, so a store cannot miss
// a table or a typed column.
func testEveryKind(t *testing.T, s store.Store) {
	ctx := t.Context()
	for _, k := range store.Kinds {
		t.Run(k.Table, func(t *testing.T) {
			created := must(s.Create(ctx, k, newObject(k, "ns", "x"), ""))(t)
			m := created.GetMeta()
			if !strings.HasPrefix(m.GetId(), k.Prefix+"_") {
				t.Fatalf("id %q lacks prefix %q", m.GetId(), k.Prefix)
			}
			namespace := "ns"
			if !k.Namespaced {
				namespace = ""
			}
			if m.GetNamespace() != namespace {
				t.Fatalf("namespace %q, want %q", m.GetNamespace(), namespace)
			}
			wantEqual(t, must(s.Get(ctx, k, namespace, "x"))(t), created)
			if got := names(must(s.List(ctx, k, store.ListOptions{}))(t)); len(got) != 1 {
				t.Fatalf("list %v, want one object", got)
			}
			updated := must(s.Update(ctx, k, created))(t)
			deleted := must(s.Delete(ctx, k, namespace, "x"))(t)
			if deleted.GetMeta().GetResourceVersion() <= updated.GetMeta().GetResourceVersion() {
				t.Fatal("delete did not bump the resource version")
			}
			_, err := s.Get(ctx, k, namespace, "x")
			wantErr(t, err, store.ErrNotFound)
		})
	}
}

func testCreate(t *testing.T, s store.Store) {
	ctx := t.Context()
	in := container("a", "c1", "", 0, map[string]string{"app": "web"})
	in.Meta.Annotations = map[string]string{"note": "x"}
	c := must(s.Create(ctx, store.Containers, in, ""))(t)
	m := c.GetMeta()
	if in.Meta.Id != "" {
		t.Fatal("Create changed its argument")
	}
	if m.GetResourceVersion() <= 0 || m.GetCreateTime() == nil || !proto.Equal(m.GetCreateTime(), m.GetUpdateTime()) {
		t.Fatalf("bad meta %v", m)
	}
	want := proto.Clone(in).(*v1.Container)
	want.Meta.Id, want.Meta.ResourceVersion, want.Meta.CreateTime, want.Meta.UpdateTime = m.Id, m.ResourceVersion, m.CreateTime, m.UpdateTime
	wantEqual(t, c, want)
	wantEqual(t, must(s.Get(ctx, store.Containers, "a", "c1"))(t), c)

	tests := []struct {
		name string
		k    *store.Kind
		obj  store.Object
		want error
	}{
		{"same name same namespace", store.Containers, container("a", "c1", "", 0, nil), store.ErrExists},
		{"same name other namespace", store.Containers, container("b", "c1", "", 0, nil), nil},
		{"same name other kind", store.Jobs, &v1.Job{Meta: meta("a", "c1", nil)}, nil},
		{"cluster-wide", store.Nodes, &v1.Node{Meta: meta("ignored", "n1", nil)}, nil},
		{"cluster-wide clears namespace before the name check", store.Nodes, &v1.Node{Meta: meta("other", "n1", nil)}, store.ErrExists},
	}
	rv := m.GetResourceVersion()
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			got, err := s.Create(ctx, tc.k, tc.obj, "")
			wantErr(t, err, tc.want)
			if err != nil {
				return
			}
			if got.GetMeta().GetResourceVersion() <= rv {
				t.Fatalf("resource version %d not above %d", got.GetMeta().GetResourceVersion(), rv)
			}
			rv = got.GetMeta().GetResourceVersion()
		})
	}
	n := must(s.Get(ctx, store.Nodes, "", "n1"))(t)
	if n.GetMeta().GetNamespace() != "" {
		t.Fatalf("cluster-wide object kept namespace %q", n.GetMeta().GetNamespace())
	}
}

func testRequestID(t *testing.T, s store.Store) {
	ctx := t.Context()
	first := must(s.Create(ctx, store.Configs, &v1.Config{Meta: meta("a", "x", nil)}, "req1"))(t)
	tests := []struct {
		name      string
		k         *store.Kind
		obj       store.Object
		requestID string
		replay    bool
		want      error
	}{
		{"retry returns the original", store.Configs, &v1.Config{Meta: meta("a", "x", nil)}, "req1", true, nil},
		{"retry with other content returns the original", store.Configs, &v1.Config{Meta: meta("a", "y", nil)}, "req1", true, nil},
		{"same request ID in another table", store.Secrets, &v1.Secret{Meta: meta("a", "x", nil)}, "req1", false, nil},
		{"new request ID, taken name", store.Configs, &v1.Config{Meta: meta("a", "x", nil)}, "req2", false, store.ErrExists},
		{"failed request ID is not remembered", store.Configs, &v1.Config{Meta: meta("a", "z", nil)}, "req2", false, nil},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			got, err := s.Create(ctx, tc.k, tc.obj, tc.requestID)
			wantErr(t, err, tc.want)
			if err != nil {
				return
			}
			if replayed := proto.Equal(got, first); replayed != tc.replay {
				t.Fatalf("replayed = %v, want %v (got %v)", replayed, tc.replay, got)
			}
		})
	}
	if got := names(must(s.List(ctx, store.Configs, store.ListOptions{}))(t)); !slices.Equal(got, []string{"a/x", "a/z"}) {
		t.Fatalf("configs %v, want [a/x a/z]", got)
	}

	// Concurrent retries create one object.
	var wg sync.WaitGroup
	ids := make([]string, 8)
	for i := range ids {
		wg.Go(func() {
			if o, err := s.Create(ctx, store.Configs, &v1.Config{Meta: meta("b", "c", nil)}, "req3"); err == nil {
				ids[i] = o.GetMeta().GetId()
			}
		})
	}
	wg.Wait()
	for _, id := range ids {
		if id == "" || id != ids[0] {
			t.Fatalf("concurrent retries got ids %v, want one id", ids)
		}
	}
}

func testGet(t *testing.T, s store.Store) {
	ctx := t.Context()
	must(s.Create(ctx, store.Containers, container("a", "c1", "", 0, nil), ""))(t)
	tests := []struct {
		name            string
		namespace, item string
		want            error
	}{
		{"found", "a", "c1", nil},
		{"other namespace", "b", "c1", store.ErrNotFound},
		{"missing", "a", "c2", store.ErrNotFound},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			got, err := s.Get(ctx, store.Containers, tc.namespace, tc.item)
			wantErr(t, err, tc.want)
			if err == nil && got.GetMeta().GetName() != tc.item {
				t.Fatalf("got %v", got)
			}
		})
	}
}

func testList(t *testing.T, s store.Store) {
	ctx := t.Context()
	web := map[string]string{"app": "web", "tier": "front"}
	api := map[string]string{"app": "api", "tier": "back"}
	for _, c := range []*v1.Container{
		container("a-b", "c1", "n1", v1.ContainerPhase_CONTAINER_PHASE_RUNNING, web),
		container("a", "c2", "n2", v1.ContainerPhase_CONTAINER_PHASE_PENDING, api),
		container("a", "c1", "n1", v1.ContainerPhase_CONTAINER_PHASE_RUNNING, web),
		container("b", "c3", "n2", v1.ContainerPhase_CONTAINER_PHASE_RUNNING, api),
	} {
		must(s.Create(ctx, store.Containers, c, ""))(t)
	}
	for i, st := range []v1.NetworkType{v1.NetworkType_NETWORK_TYPE_DEFAULT, v1.NetworkType_NETWORK_TYPE_PRIVATE, v1.NetworkType_NETWORK_TYPE_PRIVATE} {
		ns := &v1.Namespace{Meta: meta("", fmt.Sprintf("ns%d", i), nil), NetworkType: st, NamespaceId: uint32(7 + i)}
		must(s.Create(ctx, store.Namespaces, ns, ""))(t)
	}
	for i, st := range []v1.NodeState{v1.NodeState_NODE_STATE_READY, v1.NodeState_NODE_STATE_NOT_READY} {
		n := &v1.Node{Meta: meta("", fmt.Sprintf("n%d", i), nil), Cluster: "eu", Status: &v1.NodeStatus{State: st}}
		must(s.Create(ctx, store.Nodes, n, ""))(t)
	}
	must(s.Create(ctx, store.Jobs, &v1.Job{Meta: meta("a", "j1", nil), Owner: "cj1",
		Status: &v1.JobStatus{Phase: v1.JobPhase_JOB_PHASE_SUCCEEDED}}, ""))(t)

	tests := []struct {
		name string
		k    *store.Kind
		opts store.ListOptions
		want []string
	}{
		{"all, ordered by namespace then name", store.Containers, store.ListOptions{}, []string{"a/c1", "a/c2", "a-b/c1", "b/c3"}},
		{"namespace", store.Containers, store.ListOptions{Namespace: "a"}, []string{"a/c1", "a/c2"}},
		{"missing namespace", store.Containers, store.ListOptions{Namespace: "z"}, nil},
		{"selector", store.Containers, store.ListOptions{Selector: map[string]string{"app": "web"}}, []string{"a/c1", "a-b/c1"}},
		{"selector, all pairs must match", store.Containers, store.ListOptions{Selector: map[string]string{"app": "web", "tier": "back"}}, nil},
		{"selector and namespace", store.Containers, store.ListOptions{Namespace: "b", Selector: map[string]string{"tier": "back"}}, []string{"b/c3"}},
		{"enum field", store.Containers, store.ListOptions{Fields: map[string]string{"phase": "running"}}, []string{"a/c1", "a-b/c1", "b/c3"}},
		{"two fields", store.Containers, store.ListOptions{Fields: map[string]string{"phase": "running", "node": "n2"}}, []string{"b/c3"}},
		{"fields, selector and namespace", store.Containers, store.ListOptions{Namespace: "a", Selector: map[string]string{"app": "api"},
			Fields: map[string]string{"node": "n2"}}, []string{"a/c2"}},
		{"empty text field", store.Containers, store.ListOptions{Fields: map[string]string{"owner": ""}}, []string{"a/c1", "a/c2", "a-b/c1", "b/c3"}},
		{"invalid enum value", store.Containers, store.ListOptions{Fields: map[string]string{"phase": "bogus"}}, nil},
		{"unknown field", store.Containers, store.ListOptions{Fields: map[string]string{"bogus": "x"}}, nil},
		{"namespace id", store.Namespaces, store.ListOptions{Fields: map[string]string{"namespace_id": "8"}}, []string{"/ns1"}},
		{"invalid namespace id", store.Namespaces, store.ListOptions{Fields: map[string]string{"namespace_id": "x"}}, nil},
		{"network type", store.Namespaces, store.ListOptions{Fields: map[string]string{"network_type": "private"}}, []string{"/ns1", "/ns2"}},
		{"node state with underscore", store.Nodes, store.ListOptions{Fields: map[string]string{"state": "not_ready"}}, []string{"/n1"}},
		{"node cluster", store.Nodes, store.ListOptions{Fields: map[string]string{"cluster": "eu"}}, []string{"/n0", "/n1"}},
		{"job phase and owner", store.Jobs, store.ListOptions{Fields: map[string]string{"phase": "succeeded", "owner": "cj1"}}, []string{"a/j1"}},
		{"unset enum", store.Jobs, store.ListOptions{Fields: map[string]string{"phase": "unspecified"}}, nil},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if got := names(must(s.List(ctx, tc.k, tc.opts))(t)); !slices.Equal(got, tc.want) {
				t.Fatalf("got %v, want %v", got, tc.want)
			}
		})
	}
}

func testUpdate(t *testing.T, s store.Store) {
	ctx := t.Context()
	orig := must(s.Create(ctx, store.Containers, container("a", "c1", "n1", v1.ContainerPhase_CONTAINER_PHASE_PENDING, nil), ""))(t).(*v1.Container)
	tests := []struct {
		name   string
		change func(c *v1.Container)
		want   error
	}{
		{"current version", func(c *v1.Container) {}, nil},
		{"stale version", func(c *v1.Container) { c.Meta.ResourceVersion = orig.Meta.ResourceVersion }, store.ErrConflict},
		{"zero version skips the check", func(c *v1.Container) { c.Meta.ResourceVersion = 0 }, nil},
		{"missing", func(c *v1.Container) { c.Meta.Name = "c2" }, store.ErrNotFound},
		{"id and create time are kept", func(c *v1.Container) {
			c.Meta.Id, c.Meta.CreateTime = "ctr_other", timestamppb.New(time.Unix(1, 0))
		}, nil},
	}
	for i, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			cur := must(s.Get(ctx, store.Containers, "a", "c1"))(t).(*v1.Container)
			in := proto.Clone(cur).(*v1.Container)
			in.Status.Phase = v1.ContainerPhase_CONTAINER_PHASE_RUNNING
			in.Meta.Labels = map[string]string{"step": fmt.Sprint(i)}
			tc.change(in)
			got, err := s.Update(ctx, store.Containers, in)
			wantErr(t, err, tc.want)
			if err != nil {
				return
			}
			m := got.GetMeta()
			if m.GetResourceVersion() <= cur.Meta.ResourceVersion {
				t.Fatalf("resource version %d not above %d", m.GetResourceVersion(), cur.Meta.ResourceVersion)
			}
			if m.GetId() != orig.Meta.Id || !proto.Equal(m.GetCreateTime(), orig.Meta.CreateTime) {
				t.Fatalf("id or create time changed: %v", m)
			}
			if m.GetUpdateTime().AsTime().Before(m.GetCreateTime().AsTime()) {
				t.Fatalf("update time before create time: %v", m)
			}
			wantEqual(t, must(s.Get(ctx, store.Containers, "a", "c1"))(t), got)
			// Typed columns and labels follow the update.
			list := must(s.List(ctx, store.Containers, store.ListOptions{
				Selector: map[string]string{"step": fmt.Sprint(i)}, Fields: map[string]string{"phase": "running"}}))(t)
			if len(list) != 1 {
				t.Fatalf("updated object not found by its new label and phase")
			}
		})
	}
}

func testDelete(t *testing.T, s store.Store) {
	ctx := t.Context()
	c := must(s.Create(ctx, store.Containers, container("a", "c1", "", 0, nil), ""))(t)
	must(s.Create(ctx, store.Nodes, &v1.Node{Meta: meta("", "n1", nil)}, ""))(t)
	got := must(s.Delete(ctx, store.Containers, "a", "c1"))(t)
	if got.GetMeta().GetResourceVersion() <= c.GetMeta().GetResourceVersion() {
		t.Fatal("delete did not bump the resource version")
	}
	want := proto.Clone(c)
	want.(store.Object).GetMeta().ResourceVersion = got.GetMeta().GetResourceVersion()
	wantEqual(t, got, want)

	tests := []struct {
		name            string
		k               *store.Kind
		namespace, item string
		want            error
	}{
		{"deleted", store.Containers, "a", "c1", store.ErrNotFound},
		{"missing", store.Containers, "a", "c9", store.ErrNotFound},
		{"cluster-wide ignores namespace", store.Nodes, "x", "n1", nil},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			_, err := s.Delete(ctx, tc.k, tc.namespace, tc.item)
			wantErr(t, err, tc.want)
		})
	}
}

func testSubscribe(t *testing.T, s store.Store) {
	ctx := t.Context()
	sub := s.Subscribe()
	defer sub.Cancel()
	c := must(s.Create(ctx, store.Containers, container("a", "c1", "", 0, nil), ""))(t)
	n := must(s.Create(ctx, store.Nodes, &v1.Node{Meta: meta("", "n1", nil)}, ""))(t)
	in := proto.Clone(c).(*v1.Container)
	in.Status.Node = "n1"
	u := must(s.Update(ctx, store.Containers, in))(t)
	d := must(s.Delete(ctx, store.Containers, "a", "c1"))(t)

	want := []struct {
		typ v1.EventType
		k   *store.Kind
		obj store.Object
	}{
		{v1.EventType_EVENT_TYPE_ADDED, store.Containers, c},
		{v1.EventType_EVENT_TYPE_ADDED, store.Nodes, n},
		{v1.EventType_EVENT_TYPE_MODIFIED, store.Containers, u},
		{v1.EventType_EVENT_TYPE_DELETED, store.Containers, d},
	}
	var rv int64
	for _, w := range want {
		e := wantEvent(t, sub.C(), w.typ, w.k, w.obj)
		if e.Object.GetMeta().GetResourceVersion() <= rv {
			t.Fatal("events not ordered by resource version")
		}
		rv = e.Object.GetMeta().GetResourceVersion()
	}
}

func testWatch(t *testing.T, s store.Store) {
	ctx, cancel := context.WithCancel(t.Context())
	c1 := must(s.Create(ctx, store.Containers, container("a", "c1", "", 0, nil), ""))(t)
	must(s.Create(ctx, store.Containers, container("b", "c2", "", 0, nil), ""))(t)
	ch := must(store.Watch(ctx, s, store.Containers, store.ListOptions{Namespace: "a"}))(t)

	wantEvent(t, ch, v1.EventType_EVENT_TYPE_ADDED, store.Containers, c1)
	wantEvent(t, ch, v1.EventType_EVENT_TYPE_SYNCED, store.Containers, nil)
	must(s.Create(ctx, store.Containers, container("b", "c4", "", 0, nil), ""))(t)
	must(s.Create(ctx, store.Jobs, &v1.Job{Meta: meta("a", "j1", nil)}, ""))(t)
	c3 := must(s.Create(ctx, store.Containers, container("a", "c3", "", 0, nil), ""))(t)
	u1 := must(s.Update(ctx, store.Containers, c1))(t)
	d3 := must(s.Delete(ctx, store.Containers, "a", "c3"))(t)
	// Writes outside the filter would arrive before these.
	wantEvent(t, ch, v1.EventType_EVENT_TYPE_ADDED, store.Containers, c3)
	wantEvent(t, ch, v1.EventType_EVENT_TYPE_MODIFIED, store.Containers, u1)
	wantEvent(t, ch, v1.EventType_EVENT_TYPE_DELETED, store.Containers, d3)

	cancel()
	deadline := time.After(eventTimeout)
	for {
		select {
		case _, ok := <-ch:
			if !ok {
				return
			}
		case <-deadline:
			t.Fatal("watch did not end with its context")
		}
	}
}

func testNext(t *testing.T, s store.Store) {
	ctx := t.Context()
	for _, step := range []struct {
		counter string
		want    int64
	}{{"a", 1}, {"a", 2}, {"b", 1}, {"a", 3}, {"b", 2}} {
		if got := must(s.Next(ctx, step.counter))(t); got != step.want {
			t.Fatalf("Next(%q) = %d, want %d", step.counter, got, step.want)
		}
	}

	const workers, each = 8, 25
	var mu sync.Mutex
	seen := map[int64]bool{}
	var wg sync.WaitGroup
	for range workers {
		wg.Go(func() {
			for range each {
				v, err := s.Next(ctx, "c")
				if err != nil {
					t.Error(err)
					return
				}
				mu.Lock()
				seen[v] = true
				mu.Unlock()
			}
		})
	}
	wg.Wait()
	for v := int64(1); v <= workers*each; v++ {
		if !seen[v] {
			t.Fatalf("concurrent Next skipped or repeated: %d missing", v)
		}
	}
}

func testKeys(t *testing.T, s store.Store) {
	ctx := t.Context()
	const ttl = 100 * time.Millisecond
	for _, kv := range []struct {
		key, value string
		ttl        time.Duration
	}{
		{"a/1", "old", 0},
		{"a/1", "one", 0},
		{"a/2", "two", ttl},
		{"a_3", "three", 0},
		{"b/1", "b", ttl},
		{"b/1", "b", 0}, // overwriting drops the expiry
	} {
		if err := s.SetKey(ctx, kv.key, []byte(kv.value), kv.ttl); err != nil {
			t.Fatal(err)
		}
	}
	check := func(prefix string, want map[string]string) {
		t.Helper()
		got := must(s.ListKeys(ctx, prefix))(t)
		if len(got) != len(want) {
			t.Fatalf("ListKeys(%q) = %q, want %q", prefix, got, want)
		}
		for k, v := range want {
			if string(got[k]) != v {
				t.Fatalf("ListKeys(%q) = %q, want %q", prefix, got, want)
			}
		}
	}
	check("a/", map[string]string{"a/1": "one", "a/2": "two"})
	check("a_", map[string]string{"a_3": "three"})
	check("", map[string]string{"a/1": "one", "a/2": "two", "a_3": "three", "b/1": "b"})
	if err := s.DeleteKey(ctx, "a/1"); err != nil {
		t.Fatal(err)
	}
	if err := s.DeleteKey(ctx, "missing"); err != nil {
		t.Fatal(err)
	}
	time.Sleep(ttl + 50*time.Millisecond)
	check("a/", map[string]string{})
	check("", map[string]string{"a_3": "three", "b/1": "b"})
}

func testLease(t *testing.T, s store.Store) {
	ctx := t.Context()
	const ttl = 300 * time.Millisecond
	steps := []struct {
		after         time.Duration // sleep before the step
		lease, holder string
		want          string
	}{
		{0, "l", "a", "a"},
		{0, "l", "b", "a"},
		{0, "other", "b", "b"},
		{200 * time.Millisecond, "l", "a", "a"}, // renewal
		{200 * time.Millisecond, "l", "b", "a"}, // past the first expiry, before the renewed one
		{ttl + 50*time.Millisecond, "l", "b", "b"},
		{0, "l", "a", "b"},
	}
	for i, st := range steps {
		time.Sleep(st.after)
		if got := must(s.AcquireLease(ctx, st.lease, st.holder, ttl))(t); got != st.want {
			t.Fatalf("step %d: AcquireLease(%q, %q) = %q, want %q", i, st.lease, st.holder, got, st.want)
		}
	}
}

func testAudit(t *testing.T, s store.Store) {
	ctx := t.Context()
	base := time.Now().Truncate(time.Second)
	var entries []*v1.AuditEntry
	for i := range 5 {
		subject := []string{"alice", "bob"}[i%2]
		e := &v1.AuditEntry{Id: fmt.Sprint(i), Time: timestamppb.New(base.Add(time.Duration(i) * time.Second)),
			Subject: &v1.SubjectRef{Type: "user", Name: subject}, Action: "/x", Result: "OK"}
		entries = append(entries, e)
		if err := s.AppendAudit(ctx, e); err != nil {
			t.Fatal(err)
		}
	}
	tests := []struct {
		name    string
		subject string
		limit   int
		want    []int
	}{
		{"all, newest first", "", 10, []int{4, 3, 2, 1, 0}},
		{"default limit", "", 0, []int{4, 3, 2, 1, 0}},
		{"limit", "", 2, []int{4, 3}},
		{"subject", "alice", 10, []int{4, 2, 0}},
		{"subject and limit", "bob", 1, []int{3}},
		{"unknown subject", "carol", 10, nil},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			got := must(s.ListAudit(ctx, tc.subject, tc.limit))(t)
			if len(got) != len(tc.want) {
				t.Fatalf("got %d entries, want %v", len(got), tc.want)
			}
			for i, w := range tc.want {
				wantEqual(t, got[i], entries[w])
			}
		})
	}
}

func testFlows(t *testing.T, s store.Store) {
	ctx := t.Context()
	now := time.Now()
	flow := func(i int, namespace, container, node string, end time.Time) *v1.Flow {
		return &v1.Flow{StartTime: timestamppb.New(end.Add(-time.Second)), EndTime: timestamppb.New(end),
			Namespace: namespace, Container: container, Node: node, Src: "10.0.0.1", Dst: "10.0.0.2",
			DstPort: uint32(i), Protocol: v1.Protocol_PROTOCOL_TCP, Packets: 1, Bytes: 100}
	}
	old := flow(99, "a", "c1", "n1", now.Add(-2*time.Hour))
	if err := s.AppendFlows(ctx, []*v1.Flow{old}); err != nil {
		t.Fatal(err)
	}
	flows := []*v1.Flow{
		flow(0, "a", "c1", "n1", now),
		flow(1, "a", "c2", "n1", now),
		flow(2, "b", "c3", "n2", now),
	}
	if err := s.AppendFlows(ctx, flows[:2]); err != nil {
		t.Fatal(err)
	}
	if err := s.AppendFlows(ctx, flows[2:]); err != nil {
		t.Fatal(err)
	}
	tests := []struct {
		name string
		req  *v1.FlowsRequest
		want []int
	}{
		{"all, newest first, old pruned", &v1.FlowsRequest{}, []int{2, 1, 0}},
		{"namespace", &v1.FlowsRequest{Namespace: "a"}, []int{1, 0}},
		{"container", &v1.FlowsRequest{Container: "c1"}, []int{0}},
		{"node", &v1.FlowsRequest{Node: "n2"}, []int{2}},
		{"namespace and node", &v1.FlowsRequest{Namespace: "b", Node: "n1"}, nil},
		{"limit", &v1.FlowsRequest{Limit: 2}, []int{2, 1}},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			got := must(s.ListFlows(ctx, tc.req))(t)
			if len(got) != len(tc.want) {
				t.Fatalf("got %d flows, want %v", len(got), tc.want)
			}
			for i, w := range tc.want {
				wantEqual(t, got[i], flows[w])
			}
		})
	}
}
