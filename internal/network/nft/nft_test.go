package nft

import (
	"net/netip"
	"reflect"
	"slices"
	"testing"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

func ip(s string) []byte { return netip.MustParseAddr(s).AsSlice() }

func el(key, end [][]byte) element { return element{slices.Concat(key...), slices.Concat(end...)} }

func TestCompileAllow(t *testing.T) {
	tcp, udp := v1.Protocol_PROTOCOL_TCP, v1.Protocol_PROTOCOL_UDP
	entry := func(src, dst string, p v1.Protocol, port int32) *v1.PolicyEntry {
		return &v1.PolicyEntry{Src: src, Dst: dst, Protocol: p, Port: port}
	}
	for _, tc := range []struct {
		name    string
		entries []*v1.PolicyEntry
		v4, v6  allow
		err     bool
	}{
		{
			name:    "address pair, any protocol",
			entries: []*v1.PolicyEntry{entry("10.0.0.2", "10.0.0.3", 0, 0)},
			v4:      allow{any: []element{el([][]byte{ip("10.0.0.2"), ip("10.0.0.3")}, [][]byte{ip("10.0.0.2"), ip("10.0.0.3")})}},
		},
		{
			name:    "destination CIDR, TCP port",
			entries: []*v1.PolicyEntry{entry("10.0.0.2", "10.1.0.0/16", tcp, 80)},
			v4: allow{port: []element{el(
				[][]byte{ip("10.0.0.2"), ip("10.1.0.0"), {6, 0, 0, 0}, {0, 80, 0, 0}},
				[][]byte{ip("10.0.0.2"), ip("10.1.255.255"), {6, 0, 0, 0}, {0, 80, 0, 0}})}},
		},
		{
			name:    "UDP every port",
			entries: []*v1.PolicyEntry{entry("10.0.0.2", "10.0.0.3", udp, 0)},
			v4: allow{proto: []element{el(
				[][]byte{ip("10.0.0.2"), ip("10.0.0.3"), {17, 0, 0, 0}},
				[][]byte{ip("10.0.0.2"), ip("10.0.0.3"), {17, 0, 0, 0}})}},
		},
		{
			name: "contained entries and duplicates are dropped",
			entries: []*v1.PolicyEntry{
				entry("10.0.0.2", "10.1.2.3", 0, 0),
				entry("10.0.0.2", "10.0.0.0/8", 0, 0),
				entry("10.0.0.2", "10.0.0.0/8", 0, 0),
				entry("10.0.0.2", "10.1.0.0/16", 0, 0),
			},
			v4: allow{any: []element{el([][]byte{ip("10.0.0.2"), ip("10.0.0.0")}, [][]byte{ip("10.0.0.2"), ip("10.255.255.255")})}},
		},
		{
			name: "source CIDR (ingress) next to IPv4, kinds kept apart",
			entries: []*v1.PolicyEntry{
				entry("fd00::/64", "fd10::3", tcp, 443),
				entry("fd00::1", "fd10::3", 0, 0),
			},
			v6: allow{
				any: []element{el([][]byte{ip("fd00::1"), ip("fd10::3")}, [][]byte{ip("fd00::1"), ip("fd10::3")})},
				port: []element{el(
					[][]byte{ip("fd00::"), ip("fd10::3"), {6, 0, 0, 0}, {1, 187, 0, 0}},
					[][]byte{ip("fd00::ffff:ffff:ffff:ffff"), ip("fd10::3"), {6, 0, 0, 0}, {1, 187, 0, 0}})},
			},
		},
		{name: "mixed families", entries: []*v1.PolicyEntry{entry("10.0.0.2", "fd10::3", 0, 0)}, err: true},
		{name: "no single address", entries: []*v1.PolicyEntry{entry("10.0.0.0/8", "10.1.0.0/16", 0, 0)}, err: true},
		{name: "invalid address", entries: []*v1.PolicyEntry{entry("10.0.0", "10.0.0.3", 0, 0)}, err: true},
		{name: "invalid port", entries: []*v1.PolicyEntry{entry("10.0.0.2", "10.0.0.3", tcp, 70000)}, err: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			v4, v6, err := compileAllow(tc.entries)
			if tc.err {
				if err == nil {
					t.Fatal("no error")
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			if !reflect.DeepEqual(v4, tc.v4) || !reflect.DeepEqual(v6, tc.v6) {
				t.Errorf("got\n v4 %v\n v6 %v\nwant\n v4 %v\n v6 %v", v4, v6, tc.v4, tc.v6)
			}
		})
	}
}

func TestAddresses(t *testing.T) {
	for _, tc := range []struct {
		name   string
		list   []string
		v4, v6 [][]byte
		err    bool
	}{
		{name: "split and deduplicated", list: []string{"10.0.0.3", "fd10::2", "10.0.0.2", "10.0.0.3"},
			v4: [][]byte{ip("10.0.0.2"), ip("10.0.0.3")}, v6: [][]byte{ip("fd10::2")}},
		{name: "empty"},
		{name: "CIDR", list: []string{"10.0.0.0/8"}, err: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			v4, v6, err := addresses(tc.list)
			if (err != nil) != tc.err {
				t.Fatalf("error %v", err)
			}
			if !reflect.DeepEqual(v4, tc.v4) || !reflect.DeepEqual(v6, tc.v6) {
				t.Errorf("got %v %v, want %v %v", v4, v6, tc.v4, tc.v6)
			}
		})
	}
}

func TestKeys(t *testing.T) {
	for _, tc := range []struct {
		name      string
		got, want []byte
	}{
		{"port is network order, padded", portKey(7472), []byte{0x1d, 0x30, 0, 0}},
		{"protocol is padded", protoKey(17), []byte{17, 0, 0, 0}},
		{"interface name is IFNAMSIZ", ifname("atl-wg"), []byte("atl-wg\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00")},
	} {
		if !slices.Equal(tc.got, tc.want) {
			t.Errorf("%s: %v, want %v", tc.name, tc.got, tc.want)
		}
	}
}
