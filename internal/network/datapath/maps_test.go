package datapath

import (
	"encoding/binary"
	"net/netip"
	"testing"
)

func TestRemoteKey(t *testing.T) {
	for _, tc := range []struct {
		prefix  string
		bits    uint32
		addr    string
		invalid bool
	}{
		{prefix: "10.1.2.0/24", bits: 32 + 96 + 24, addr: "::ffff:10.1.2.0"},
		{prefix: "10.1.2.3/24", bits: 32 + 96 + 24, addr: "::ffff:10.1.2.0"}, // masked
		{prefix: "10.1.2.3/32", bits: 32 + 128, addr: "::ffff:10.1.2.3"},
		{prefix: "fd00:1::/64", bits: 32 + 64, addr: "fd00:1::"},
		{prefix: "::/0", bits: 32, addr: "::"},
		{invalid: true},
	} {
		t.Run(tc.prefix, func(t *testing.T) {
			var p netip.Prefix
			if !tc.invalid {
				p = netip.MustParsePrefix(tc.prefix)
			}
			k, err := remoteKey(9, p)
			if tc.invalid {
				if err == nil {
					t.Fatal("invalid prefix accepted")
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			if k.Prefixlen != tc.bits || k.DomainId != 9 || netip.AddrFrom16(k.Addr) != netip.MustParseAddr(tc.addr) {
				t.Fatalf("key %+v", k)
			}
		})
	}
}

func TestServiceKey(t *testing.T) {
	k := serviceKey(Service{DomainID: 1, Proto: 6, Addr: netip.MustParseAddrPort("10.96.0.10:443")})
	// Port in network byte order, IPv4 address IPv4-mapped, as connect4 builds it.
	if b := binary.NativeEndian.AppendUint16(nil, k.Port); b[0] != 0x01 || b[1] != 0xbb || netip.AddrFrom16(k.Addr) != netip.MustParseAddr("::ffff:10.96.0.10") || k.Slot != 0 {
		t.Fatalf("key %+v", k)
	}
}

func TestReasonString(t *testing.T) {
	for r, want := range map[Reason]string{ReasonSpoof: "spoof", ReasonNoRoute: "no_route", Reason(200): "reason(200)"} {
		if got := r.String(); got != want {
			t.Errorf("%d: %q, want %q", r, got, want)
		}
	}
}
