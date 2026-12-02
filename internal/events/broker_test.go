package events

import "testing"

func TestBrokerFiltersAndDelivers(t *testing.T) {
	b := NewBroker[int]()
	even := b.Subscribe(func(v int) bool { return v%2 == 0 })
	all := b.Subscribe(nil)
	defer even.Cancel()
	defer all.Cancel()

	for i := 1; i <= 4; i++ {
		b.Publish(i)
	}

	if got := drain(all.C(), 4); len(got) != 4 {
		t.Fatalf("all subscriber got %v, want 4 values", got)
	}
	if got := drain(even.C(), 2); len(got) != 2 || got[0] != 2 || got[1] != 4 {
		t.Fatalf("even subscriber got %v, want [2 4]", got)
	}
}

func TestBrokerDropsSlowSubscriber(t *testing.T) {
	b := NewBroker[int]()
	sub := b.Subscribe(nil)
	for i := 0; i <= buffer; i++ {
		b.Publish(i)
	}
	n := 0
	for range sub.C() {
		n++
	}
	if n != buffer {
		t.Fatalf("got %d values before close, want %d", n, buffer)
	}
}

func TestCancelIsIdempotent(t *testing.T) {
	b := NewBroker[int]()
	sub := b.Subscribe(nil)
	sub.Cancel()
	sub.Cancel()
	b.Publish(1)
	if _, ok := <-sub.C(); ok {
		t.Fatal("cancelled subscription received a value")
	}
}

func drain(ch <-chan int, n int) []int {
	var out []int
	for len(out) < n {
		out = append(out, <-ch)
	}
	return out
}

func TestCloseAll(t *testing.T) {
	b := NewBroker[int]()
	a, c := b.Subscribe(nil), b.Subscribe(nil)
	b.Publish(1)
	b.CloseAll()
	for _, sub := range []*Subscription[int]{a, c} {
		if v, ok := <-sub.C(); !ok || v != 1 {
			t.Fatalf("got %d, %v; want the queued value 1", v, ok)
		}
		if _, ok := <-sub.C(); ok {
			t.Fatal("subscription still open after CloseAll")
		}
	}
	later := b.Subscribe(nil)
	b.Publish(2)
	if v := <-later.C(); v != 2 {
		t.Fatalf("new subscriber got %d, want 2", v)
	}
}
