// Package memory is the in-memory store: used by tests and by a Manager
// without Postgres, whose state is rebuilt from agent reports on restart.
package memory

import (
	"cmp"
	"context"
	"slices"
	"strings"
	"sync"
	"time"

	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/events"
	"github.com/hasirciogluhq/atellar/internal/store"
)

const (
	flowRetention = time.Hour
	auditMax      = 100_000
)

type entry struct {
	value   []byte
	expires time.Time
}

type lease struct {
	holder  string
	expires time.Time
}

// Store keeps everything in maps; reads and writes copy objects.
type Store struct {
	broker *events.Broker[store.Event]
	now    func() time.Time

	mu       sync.Mutex
	rv       int64
	objects  map[*store.Kind]map[string]store.Object // by namespace/name
	requests map[string]store.Object
	counters map[string]int64
	keys     map[string]entry
	leases   map[string]lease
	audit    []*v1.AuditEntry
	flows    []*v1.Flow
}

func New() *Store {
	return &Store{
		broker:   events.NewBroker[store.Event](),
		now:      time.Now,
		objects:  map[*store.Kind]map[string]store.Object{},
		requests: map[string]store.Object{},
		counters: map[string]int64{},
		keys:     map[string]entry{},
		leases:   map[string]lease{},
	}
}

func key(namespace, name string) string { return namespace + "/" + name }

func (s *Store) table(k *store.Kind) map[string]store.Object {
	t, ok := s.objects[k]
	if !ok {
		t = map[string]store.Object{}
		s.objects[k] = t
	}
	return t
}

func clone(o store.Object) store.Object { return proto.Clone(o).(store.Object) }

func (s *Store) Get(_ context.Context, k *store.Kind, namespace, name string) (store.Object, error) {
	if !k.Namespaced {
		namespace = ""
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	o, ok := s.table(k)[key(namespace, name)]
	if !ok {
		return nil, store.ErrNotFound
	}
	return clone(o), nil
}

func (s *Store) List(_ context.Context, k *store.Kind, opts store.ListOptions) ([]store.Object, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	var out []store.Object
	for _, o := range s.table(k) {
		if store.Filter(k, o, opts) {
			out = append(out, clone(o))
		}
	}
	slices.SortFunc(out, func(a, b store.Object) int {
		am, bm := a.GetMeta(), b.GetMeta()
		return cmp.Or(strings.Compare(am.GetNamespace(), bm.GetNamespace()), strings.Compare(am.GetName(), bm.GetName()))
	})
	return out, nil
}

func (s *Store) Create(_ context.Context, k *store.Kind, obj store.Object, requestID string) (store.Object, error) {
	s.mu.Lock()
	if requestID != "" {
		if o, ok := s.requests[k.Table+"/"+requestID]; ok {
			s.mu.Unlock()
			return clone(o), nil
		}
	}
	obj = clone(obj)
	m := obj.GetMeta()
	if !k.Namespaced {
		m.Namespace = ""
	}
	t := s.table(k)
	if _, ok := t[key(m.Namespace, m.Name)]; ok {
		s.mu.Unlock()
		return nil, store.ErrExists
	}
	s.rv++
	now := timestamppb.New(s.now())
	m.Id, m.ResourceVersion, m.CreateTime, m.UpdateTime = store.NewID(k.Prefix), s.rv, now, now
	t[key(m.Namespace, m.Name)] = obj
	if requestID != "" {
		s.requests[k.Table+"/"+requestID] = obj
	}
	s.mu.Unlock()
	return s.publish(v1.EventType_EVENT_TYPE_ADDED, k, obj), nil
}

func (s *Store) Update(_ context.Context, k *store.Kind, obj store.Object) (store.Object, error) {
	s.mu.Lock()
	obj = clone(obj)
	m := obj.GetMeta()
	if !k.Namespaced {
		m.Namespace = ""
	}
	t := s.table(k)
	old, ok := t[key(m.Namespace, m.Name)]
	if !ok {
		s.mu.Unlock()
		return nil, store.ErrNotFound
	}
	om := old.GetMeta()
	if m.ResourceVersion != 0 && m.ResourceVersion != om.ResourceVersion {
		s.mu.Unlock()
		return nil, store.ErrConflict
	}
	s.rv++
	m.Id, m.CreateTime, m.ResourceVersion, m.UpdateTime = om.Id, om.CreateTime, s.rv, timestamppb.New(s.now())
	t[key(m.Namespace, m.Name)] = obj
	s.mu.Unlock()
	return s.publish(v1.EventType_EVENT_TYPE_MODIFIED, k, obj), nil
}

func (s *Store) Delete(_ context.Context, k *store.Kind, namespace, name string) (store.Object, error) {
	if !k.Namespaced {
		namespace = ""
	}
	s.mu.Lock()
	t := s.table(k)
	o, ok := t[key(namespace, name)]
	if !ok {
		s.mu.Unlock()
		return nil, store.ErrNotFound
	}
	delete(t, key(namespace, name))
	s.rv++
	o = clone(o)
	o.GetMeta().ResourceVersion = s.rv
	s.mu.Unlock()
	return s.publish(v1.EventType_EVENT_TYPE_DELETED, k, o), nil
}

// publish sends a copy to subscribers and returns another copy to the caller.
func (s *Store) publish(t v1.EventType, k *store.Kind, o store.Object) store.Object {
	s.broker.Publish(store.Event{Type: t, Kind: k, Object: clone(o)})
	return clone(o)
}

func (s *Store) Subscribe() *events.Subscription[store.Event] { return s.broker.Subscribe(nil) }

func (s *Store) Next(_ context.Context, counter string) (int64, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.counters[counter]++
	return s.counters[counter], nil
}

func (s *Store) SetKey(_ context.Context, k string, value []byte, ttl time.Duration) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	e := entry{value: slices.Clone(value)}
	if ttl > 0 {
		e.expires = s.now().Add(ttl)
	}
	s.keys[k] = e
	return nil
}

func (s *Store) ListKeys(_ context.Context, prefix string) (map[string][]byte, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := map[string][]byte{}
	now := s.now()
	for k, e := range s.keys {
		if !e.expires.IsZero() && !now.Before(e.expires) {
			delete(s.keys, k)
			continue
		}
		if strings.HasPrefix(k, prefix) {
			out[k] = slices.Clone(e.value)
		}
	}
	return out, nil
}

func (s *Store) DeleteKey(_ context.Context, k string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	delete(s.keys, k)
	return nil
}

func (s *Store) AcquireLease(_ context.Context, name, holder string, ttl time.Duration) (string, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	now := s.now()
	if l, ok := s.leases[name]; ok && l.holder != holder && now.Before(l.expires) {
		return l.holder, nil
	}
	s.leases[name] = lease{holder: holder, expires: now.Add(ttl)}
	return holder, nil
}

func (s *Store) AppendAudit(_ context.Context, e *v1.AuditEntry) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.audit = append(s.audit, proto.Clone(e).(*v1.AuditEntry))
	if len(s.audit) > auditMax {
		s.audit = s.audit[len(s.audit)-auditMax:]
	}
	return nil
}

func (s *Store) ListAudit(_ context.Context, subject string, limit int) ([]*v1.AuditEntry, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if limit <= 0 {
		limit = store.DefaultLimit
	}
	var out []*v1.AuditEntry
	for i := len(s.audit) - 1; i >= 0 && len(out) < limit; i-- {
		if subject == "" || s.audit[i].GetSubject().GetName() == subject {
			out = append(out, proto.Clone(s.audit[i]).(*v1.AuditEntry))
		}
	}
	return out, nil
}

func (s *Store) AppendFlows(_ context.Context, flows []*v1.Flow) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	cutoff := s.now().Add(-flowRetention)
	i := 0
	for i < len(s.flows) && s.flows[i].GetEndTime().AsTime().Before(cutoff) {
		i++
	}
	s.flows = s.flows[i:]
	for _, f := range flows {
		s.flows = append(s.flows, proto.Clone(f).(*v1.Flow))
	}
	return nil
}

func (s *Store) ListFlows(_ context.Context, req *v1.FlowsRequest) ([]*v1.Flow, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	limit := int(req.GetLimit())
	if limit <= 0 {
		limit = store.DefaultLimit
	}
	var out []*v1.Flow
	for i := len(s.flows) - 1; i >= 0 && len(out) < limit; i-- {
		if store.FlowMatches(s.flows[i], req) {
			out = append(out, proto.Clone(s.flows[i]).(*v1.Flow))
		}
	}
	return out, nil
}

func (s *Store) Close() { s.broker.CloseAll() }
