package manager

import (
	"net/netip"
	"slices"
	"testing"
)

func TestNATEndpoints(t *testing.T) {
	a, b := netip.MustParseAddrPort("10.0.0.1:51820"), netip.MustParseAddrPort("10.0.0.1:45500")
	tests := []struct {
		name   string
		seen   map[netip.AddrPort]int
		status []string
		want   []netip.AddrPort
	}{
		{"none", nil, nil, []netip.AddrPort{}},
		{"status only", nil, []string{a.String(), "bad"}, []netip.AddrPort{a}},
		{"most observers first", map[netip.AddrPort]int{b: 1, a: 1}, []string{a.String()}, []netip.AddrPort{a, b}},
		{"ties by address", map[netip.AddrPort]int{a: 1, b: 1}, nil, []netip.AddrPort{b, a}},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			if got := natEndpoints(tt.seen, tt.status); !slices.Equal(got, tt.want) {
				t.Fatalf("natEndpoints = %v, want %v", got, tt.want)
			}
		})
	}
}
