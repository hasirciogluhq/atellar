package ingress

import (
	"bytes"
	"encoding/hex"
	"net/netip"
	"testing"
)

func TestProxyHeader(t *testing.T) {
	sig := "0d0a0d0a000d0a515549540a"
	for _, tc := range []struct {
		name     string
		src, dst string
		want     string
	}{
		{"ipv4", "203.0.113.7:51000", "198.51.100.1:5432",
			sig + "21" + "11" + "000c" + "cb007107" + "c6336401" + "c738" + "1538"},
		{"ipv4-mapped", "[::ffff:203.0.113.7]:51000", "198.51.100.1:5432",
			sig + "21" + "11" + "000c" + "cb007107" + "c6336401" + "c738" + "1538"},
		{"ipv6", "[2001:db8::1]:443", "[2001:db8::2]:8443",
			sig + "21" + "21" + "0024" + "20010db8000000000000000000000001" + "20010db8000000000000000000000002" + "01bb" + "20fb"},
		{"mixed", "[2001:db8::1]:1", "192.0.2.1:2",
			sig + "21" + "21" + "0024" + "20010db8000000000000000000000001" + "00000000000000000000ffffc0000201" + "0001" + "0002"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got := proxyHeader(netip.MustParseAddrPort(tc.src), netip.MustParseAddrPort(tc.dst))
			want, _ := hex.DecodeString(tc.want)
			if !bytes.Equal(got, want) {
				t.Fatalf("got  %x\nwant %x", got, want)
			}
		})
	}
}
