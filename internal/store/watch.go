package store

import (
	"context"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

// Watch sends every matching object as ADDED, one SYNCED event (no object),
// then live changes. The channel closes when ctx ends or the subscriber falls
// too far behind; the caller then watches again.
func Watch(ctx context.Context, s Store, k *Kind, opts ListOptions) (<-chan Event, error) {
	// Subscribe before listing so nothing written in between is lost; events
	// older than the listed version of an object are skipped below.
	sub := s.Subscribe()
	objs, err := s.List(ctx, k, opts)
	if err != nil {
		sub.Cancel()
		return nil, err
	}
	out := make(chan Event)
	go func() {
		defer close(out)
		defer sub.Cancel()
		seen := make(map[string]int64, len(objs))
		send := func(e Event) bool {
			select {
			case out <- e:
				return true
			case <-ctx.Done():
				return false
			}
		}
		for _, o := range objs {
			seen[o.GetMeta().GetId()] = o.GetMeta().GetResourceVersion()
			if !send(Event{Type: v1.EventType_EVENT_TYPE_ADDED, Kind: k, Object: o}) {
				return
			}
		}
		if !send(Event{Type: v1.EventType_EVENT_TYPE_SYNCED, Kind: k}) {
			return
		}
		for {
			select {
			case <-ctx.Done():
				return
			case e, ok := <-sub.C():
				if !ok {
					return
				}
				if e.Kind != k || !Filter(k, e.Object, opts) {
					continue
				}
				m := e.Object.GetMeta()
				if rv, ok := seen[m.GetId()]; ok && m.GetResourceVersion() <= rv {
					continue
				}
				if e.Type == v1.EventType_EVENT_TYPE_DELETED {
					delete(seen, m.GetId())
				} else {
					seen[m.GetId()] = m.GetResourceVersion()
				}
				if !send(e) {
					return
				}
			}
		}
	}()
	return out, nil
}
