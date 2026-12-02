// Package stream is the sync protocol of every bidirectional stream: the
// parent keeps a Feed per child (the resources that child needs), sends it as
// a snapshot followed by a synced marker, then only deltas; the child applies
// them to a Mirror. Subscribers track dirty keys instead of queueing
// messages, so a slow child gets the latest value of each changed key and is
// never dropped.
package stream

import (
	"context"
	"strings"
	"sync"

	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

// batch is the most changes sent in one message.
const batch = 256

// Key is the stream key of a resource: "<kind>/<id>".
func Key(kind, id string) string { return kind + "/" + id }

// ObjectKey is the key of an API object: "<kind>/<namespace>/<name>".
func ObjectKey(kind string, o interface{ GetMeta() *v1.Meta }) string {
	return Key(kind, o.GetMeta().GetNamespace()+"/"+o.GetMeta().GetName())
}

// Feed is a keyed set of resources served to one or more subscribers.
type Feed struct {
	mu    sync.Mutex
	rev   int64
	items map[string]*v1.Resource
	subs  map[*subscriber]struct{}
}

type subscriber struct {
	dirty map[string]struct{}
	wake  chan struct{}
}

func NewFeed() *Feed {
	return &Feed{items: map[string]*v1.Resource{}, subs: map[*subscriber]struct{}{}}
}

// Put sets a resource; an unchanged value is not sent again.
func (f *Feed) Put(key string, r *v1.Resource) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if old, ok := f.items[key]; ok && proto.Equal(old, r) {
		return
	}
	f.items[key] = r
	f.markLocked(key)
}

func (f *Feed) Delete(key string) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if _, ok := f.items[key]; !ok {
		return
	}
	delete(f.items, key)
	f.markLocked(key)
}

// Sync makes the keys starting with prefix exactly items: missing keys are
// deleted, others put.
func (f *Feed) Sync(prefix string, items map[string]*v1.Resource) {
	f.mu.Lock()
	var gone []string
	for k := range f.items {
		if _, keep := items[k]; !keep && strings.HasPrefix(k, prefix) {
			gone = append(gone, k)
		}
	}
	f.mu.Unlock()
	for _, k := range gone {
		f.Delete(k)
	}
	for k, r := range items {
		f.Put(k, r)
	}
}

// Get returns the current value of a key.
func (f *Feed) Get(key string) (*v1.Resource, bool) {
	f.mu.Lock()
	defer f.mu.Unlock()
	r, ok := f.items[key]
	return r, ok
}

func (f *Feed) markLocked(key string) {
	f.rev++
	for s := range f.subs {
		s.dirty[key] = struct{}{}
		select {
		case s.wake <- struct{}{}:
		default:
		}
	}
}

// Serve sends the snapshot, the synced marker and then every change until
// ctx ends or send fails.
func (f *Feed) Serve(ctx context.Context, send func(*v1.Changes) error) error {
	s := &subscriber{dirty: map[string]struct{}{}, wake: make(chan struct{}, 1)}
	f.mu.Lock()
	for k := range f.items {
		s.dirty[k] = struct{}{}
	}
	f.subs[s] = struct{}{}
	f.mu.Unlock()
	defer func() {
		f.mu.Lock()
		delete(f.subs, s)
		f.mu.Unlock()
	}()

	synced := false
	for {
		changes := f.drain(s)
		if !synced {
			changes = append(changes, &v1.Change{Synced: true, Revision: f.revision()})
			synced = true
		}
		for len(changes) > 0 {
			n := min(len(changes), batch)
			if err := send(&v1.Changes{Changes: changes[:n]}); err != nil {
				return err
			}
			changes = changes[n:]
		}
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-s.wake:
		}
	}
}

func (f *Feed) revision() int64 {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.rev
}

// drain turns the subscriber's dirty keys into changes with current values.
func (f *Feed) drain(s *subscriber) []*v1.Change {
	f.mu.Lock()
	defer f.mu.Unlock()
	out := make([]*v1.Change, 0, len(s.dirty))
	for k := range s.dirty {
		out = append(out, &v1.Change{Revision: f.rev, Key: k, Put: f.items[k]})
	}
	clear(s.dirty)
	return out
}

// Mirror is the child's copy of a Feed.
type Mirror struct {
	items map[string]*v1.Resource
	// seen collects keys of a snapshot in progress; nil once synced.
	seen   map[string]struct{}
	synced bool
}

func NewMirror() *Mirror {
	return &Mirror{items: map[string]*v1.Resource{}, seen: map[string]struct{}{}}
}

// Update is one applied change; Put is nil for deletes.
type Update struct {
	Key string
	Old *v1.Resource
	Put *v1.Resource
}

// Reset starts a new snapshot after reconnecting: keys the new snapshot does
// not contain are deleted when it completes.
func (m *Mirror) Reset() {
	m.seen = map[string]struct{}{}
	m.synced = false
}

// Apply applies changes and returns what actually changed.
func (m *Mirror) Apply(cs *v1.Changes) []Update {
	var out []Update
	for _, c := range cs.GetChanges() {
		if c.GetSynced() {
			for k, old := range m.items {
				if _, ok := m.seen[k]; !ok {
					delete(m.items, k)
					out = append(out, Update{Key: k, Old: old})
				}
			}
			m.seen, m.synced = nil, true
			continue
		}
		if m.seen != nil {
			m.seen[c.GetKey()] = struct{}{}
		}
		old, had := m.items[c.GetKey()]
		switch {
		case c.GetPut() == nil && had:
			delete(m.items, c.GetKey())
			out = append(out, Update{Key: c.GetKey(), Old: old})
		case c.GetPut() != nil && (!had || !proto.Equal(old, c.GetPut())):
			m.items[c.GetKey()] = c.GetPut()
			out = append(out, Update{Key: c.GetKey(), Old: old, Put: c.GetPut()})
		}
	}
	return out
}

// Synced reports whether the current snapshot is complete.
func (m *Mirror) Synced() bool { return m.synced }

// Items returns the current resources; callers must not modify them.
func (m *Mirror) Items() map[string]*v1.Resource { return m.items }
