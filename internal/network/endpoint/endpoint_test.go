package endpoint

import (
	"net/netip"
	"testing"
)

func TestMAC(t *testing.T) {
	for _, tc := range []struct{ ip, mac string }{
		{"10.12.44.3", "02:a7:0a:0c:2c:03"},
		{"0.0.0.1", "02:a7:00:00:00:01"},
		{"255.255.255.255", "02:a7:ff:ff:ff:ff"},
	} {
		if got := MAC(netip.MustParseAddr(tc.ip)).String(); got != tc.mac {
			t.Errorf("MAC(%s) = %s, want %s", tc.ip, got, tc.mac)
		}
	}
}
