// Package events is the in-process event bus. Every state change is
// published here and fanned out to open watches and sync streams.
package events

import "sync"

// buffer is the per-subscriber queue length. A subscriber that falls this far
// behind is dropped; its client reconnects and gets a fresh snapshot.
const buffer = 1024

// Broker fans out values to subscribers.
type Broker[T any] struct {
	mu   sync.RWMutex
	subs map[*Subscription[T]]struct{}
}

func NewBroker[T any]() *Broker[T] {
	return &Broker[T]{subs: make(map[*Subscription[T]]struct{})}
}

// Subscription receives values accepted by its filter.
type Subscription[T any] struct {
	broker *Broker[T]
	filter func(T) bool
	ch     chan T
	once   sync.Once
}

// C is closed when the subscription is cancelled or dropped for being slow.
func (s *Subscription[T]) C() <-chan T { return s.ch }

func (s *Subscription[T]) Cancel() {
	s.broker.mu.Lock()
	defer s.broker.mu.Unlock()
	s.closeLocked()
}

func (s *Subscription[T]) closeLocked() {
	s.once.Do(func() {
		delete(s.broker.subs, s)
		close(s.ch)
	})
}

// Subscribe registers a subscriber. A nil filter accepts everything.
func (b *Broker[T]) Subscribe(filter func(T) bool) *Subscription[T] {
	sub := &Subscription[T]{broker: b, filter: filter, ch: make(chan T, buffer)}
	b.mu.Lock()
	b.subs[sub] = struct{}{}
	b.mu.Unlock()
	return sub
}

// Publish never blocks: subscribers whose queue is full are dropped.
func (b *Broker[T]) Publish(v T) {
	b.mu.RLock()
	var slow []*Subscription[T]
	for sub := range b.subs {
		if sub.filter != nil && !sub.filter(v) {
			continue
		}
		select {
		case sub.ch <- v:
		default:
			slow = append(slow, sub)
		}
	}
	b.mu.RUnlock()

	if len(slow) == 0 {
		return
	}
	b.mu.Lock()
	for _, sub := range slow {
		sub.closeLocked()
	}
	b.mu.Unlock()
}

// CloseAll drops every current subscriber, e.g. when the source lost events
// and subscribers must resync from a fresh snapshot.
func (b *Broker[T]) CloseAll() {
	b.mu.Lock()
	defer b.mu.Unlock()
	for sub := range b.subs {
		sub.closeLocked()
	}
}
