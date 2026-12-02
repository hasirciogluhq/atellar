package ipam

import (
	"errors"
	"net/netip"
	"testing"
	"time"
)

func TestNextBlock(t *testing.T) {
	p := netip.MustParsePrefix
	tests := []struct {
		name string
		pool string
		bits int
		used []string
		want string
		err  bool
	}{
		{"first", "10.128.0.0/9", 26, nil, "10.128.0.0/26", false},
		{"skips used", "10.128.0.0/9", 26, []string{"10.128.0.0/26", "10.128.0.64/26"}, "10.128.0.128/26", false},
		{"skips overlapping bigger", "10.128.0.0/9", 26, []string{"10.128.0.0/24"}, "10.128.1.0/26", false},
		{"v6", "fd00:a7e1:1::/48", 120, []string{"fd00:a7e1:1::/120"}, "fd00:a7e1:1::100/120", false},
		{"exhausted", "10.0.0.0/25", 26, []string{"10.0.0.0/26", "10.0.0.64/26"}, "", true},
		{"too big", "10.0.0.0/25", 24, nil, "", true},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var used []netip.Prefix
			for _, u := range tt.used {
				used = append(used, p(u))
			}
			got, err := NextBlock(p(tt.pool), tt.bits, used)
			if (err != nil) != tt.err {
				t.Fatalf("err = %v, want error %v", err, tt.err)
			}
			if !tt.err && got != p(tt.want) {
				t.Fatalf("got %s, want %s", got, tt.want)
			}
		})
	}
}

func TestNth(t *testing.T) {
	tests := []struct {
		prefix string
		n      int64
		want   string
		err    bool
	}{
		{"100.64.0.0/10", 1, "100.64.0.1", false},
		{"100.64.0.0/10", 256, "100.64.1.0", false},
		{"fd00::/64", 17, "fd00::11", false},
		{"10.0.0.0/30", 4, "", true},
		{"10.0.0.0/30", -1, "", true},
	}
	for _, tt := range tests {
		got, err := Nth(netip.MustParsePrefix(tt.prefix), tt.n)
		if (err != nil) != tt.err || (!tt.err && got.String() != tt.want) {
			t.Errorf("Nth(%s, %d) = %v, %v; want %s", tt.prefix, tt.n, got, err, tt.want)
		}
	}
}

func TestAllocatorCooldown(t *testing.T) {
	a := NewAllocator()
	a.AddBlock(netip.MustParsePrefix("10.0.0.0/31"))
	a.AddBlock(netip.MustParsePrefix("10.0.0.0/31"))
	now := time.Unix(0, 0)

	x, _ := a.Allocate("a", now)
	y, _ := a.Allocate("b", now)
	if _, err := a.Allocate("c", now); !errors.Is(err, ErrExhausted) {
		t.Fatalf("want ErrExhausted, got %v", err)
	}
	a.Release(x, now)
	if a.Free(now) != 0 {
		t.Fatal("released address is free during cooldown")
	}
	if _, err := a.Allocate("c", now.Add(Cooldown-time.Second)); err == nil {
		t.Fatal("allocated a cooling address")
	}
	got, err := a.Allocate("c", now.Add(Cooldown))
	if err != nil || got != x {
		t.Fatalf("after cooldown got %v, %v; want %v", got, err, x)
	}
	if o, _ := a.Owner(y); o != "b" {
		t.Fatalf("owner of %v = %q", y, o)
	}
	a.Release(y, now)
	a.Use(y, "d")
	if o, _ := a.Owner(y); o != "d" || a.Free(now) != 0 {
		t.Fatal("Use did not take the address over")
	}
}
