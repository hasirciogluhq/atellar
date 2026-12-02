package stream

import (
	"context"
	"testing"
	"time"

	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

func ns(name string, id uint32) *v1.Resource {
	return &v1.Resource{Kind: &v1.Resource_Namespace{Namespace: &v1.Namespace{
		Meta: &v1.Meta{Name: name}, NamespaceId: id,
	}}}
}

// serve runs a Feed into a Mirror and returns a function that waits until
// the mirror satisfies cond.
func serve(t *testing.T, f *Feed, m *Mirror) func(cond func() bool) {
	t.Helper()
	ch := make(chan *v1.Changes, 64)
	ctx, cancel := context.WithCancel(context.Background())
	t.Cleanup(cancel)
	go f.Serve(ctx, func(c *v1.Changes) error { ch <- c; return nil })
	return func(cond func() bool) {
		t.Helper()
		deadline := time.After(2 * time.Second)
		for !cond() {
			select {
			case c := <-ch:
				m.Apply(c)
			case <-deadline:
				t.Fatalf("timeout; mirror has %d items, synced=%v", len(m.Items()), m.Synced())
			}
		}
	}
}

func TestFeedSnapshotThenDeltas(t *testing.T) {
	f := NewFeed()
	f.Put("ns/a", ns("a", 1))
	f.Put("ns/b", ns("b", 2))
	m := NewMirror()
	wait := serve(t, f, m)
	wait(func() bool { return m.Synced() && len(m.Items()) == 2 })

	f.Put("ns/a", ns("a", 10))
	f.Delete("ns/b")
	f.Put("ns/c", ns("c", 3))
	wait(func() bool {
		a := m.Items()["ns/a"]
		_, hasB := m.Items()["ns/b"]
		return a != nil && a.GetNamespace().GetNamespaceId() == 10 && !hasB && m.Items()["ns/c"] != nil
	})
}

func TestFeedSync(t *testing.T) {
	f := NewFeed()
	f.Put("ns/a", ns("a", 1))
	f.Put("ns/b", ns("b", 2))
	f.Put("other/x", ns("x", 9))
	f.Sync("ns/", map[string]*v1.Resource{"ns/b": ns("b", 2), "ns/c": ns("c", 3)})
	for key, want := range map[string]bool{"ns/a": false, "ns/b": true, "ns/c": true, "other/x": true} {
		if _, ok := f.Get(key); ok != want {
			t.Errorf("%s present = %v, want %v", key, ok, want)
		}
	}
}

func TestMirrorReconnectDropsMissing(t *testing.T) {
	m := NewMirror()
	m.Apply(&v1.Changes{Changes: []*v1.Change{{Key: "ns/a", Put: ns("a", 1)}, {Key: "ns/b", Put: ns("b", 2)}, {Synced: true}}})
	m.Reset()
	ups := m.Apply(&v1.Changes{Changes: []*v1.Change{{Key: "ns/a", Put: ns("a", 1)}, {Synced: true}}})
	if len(ups) != 1 || ups[0].Key != "ns/b" || ups[0].Put != nil {
		t.Fatalf("updates = %+v, want delete of ns/b only", ups)
	}
	if len(m.Items()) != 1 || !m.Synced() {
		t.Fatalf("items = %d synced = %v", len(m.Items()), m.Synced())
	}
}

func TestMirrorIgnoresUnchanged(t *testing.T) {
	m := NewMirror()
	m.Apply(&v1.Changes{Changes: []*v1.Change{{Key: "ns/a", Put: ns("a", 1)}}})
	if ups := m.Apply(&v1.Changes{Changes: []*v1.Change{{Key: "ns/a", Put: ns("a", 1)}, {Key: "ns/zz"}}}); len(ups) != 0 {
		t.Fatalf("updates = %+v, want none", ups)
	}
}

func TestSlowSubscriberGetsLatestValue(t *testing.T) {
	f := NewFeed()
	m := NewMirror()
	block := make(chan struct{})
	got := make(chan *v1.Changes, 1024)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go f.Serve(ctx, func(c *v1.Changes) error { <-block; got <- c; return nil })
	for i := range 1000 {
		f.Put("ns/a", ns("a", uint32(i)))
	}
	close(block)
	deadline := time.After(2 * time.Second)
	for {
		select {
		case c := <-got:
			m.Apply(c)
		case <-deadline:
			t.Fatal("timeout")
		}
		if a := m.Items()["ns/a"]; a != nil && a.GetNamespace().GetNamespaceId() == 999 {
			return
		}
	}
}

func TestWrapUnwrap(t *testing.T) {
	for _, m := range []proto.Message{&v1.Namespace{NamespaceId: 3}, &v1.Peer{Node: "n1"}, &v1.ClusterConfig{Cluster: "eu"}} {
		got, kind := Unwrap(Wrap(m))
		if !proto.Equal(got, m) || kind == "" {
			t.Errorf("round trip of %T = %v (%s)", m, got, kind)
		}
	}
	if m, kind := Unwrap(&v1.Resource{}); m != nil || kind != "" {
		t.Error("empty resource unwrapped to something")
	}
	if _, kind := Unwrap(Wrap(&v1.Route{})); kind != "route" {
		t.Errorf("kind = %q, want route", kind)
	}
}
