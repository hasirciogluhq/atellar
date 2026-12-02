package backbone

import (
	"net"
	"net/netip"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/vishvananda/netlink"
	"golang.zx2c4.com/wireguard/wgctrl/wgtypes"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

func key(t *testing.T) wgtypes.Key {
	t.Helper()
	k, err := wgtypes.GeneratePrivateKey()
	if err != nil {
		t.Fatal(err)
	}
	return k.PublicKey()
}

func TestParsePeer(t *testing.T) {
	kk := key(t)
	k := kk.String()
	tests := []struct {
		name string
		in   *v1.Peer
		want *peer // nil: error
	}{
		{"wireguard", &v1.Peer{Node: "n", BackboneIp: "100.64.0.2", PublicKey: k, PathType: v1.PathType_PATH_TYPE_WIREGUARD_DIRECT,
			Endpoint: "1.2.3.4:51820", Candidates: []string{"10.0.0.2:7474"}, Keepalive: true},
			&peer{node: "n", ip: netip.MustParseAddr("100.64.0.2"), path: v1.PathType_PATH_TYPE_WIREGUARD_DIRECT, key: kk,
				endpoint: netip.MustParseAddrPort("1.2.3.4:51820"), keepalive: true, candidates: []netip.AddrPort{netip.MustParseAddrPort("10.0.0.2:7474")}}},
		{"learned endpoint", &v1.Peer{Node: "n", BackboneIp: "100.64.0.2", PublicKey: k, PathType: v1.PathType_PATH_TYPE_WIREGUARD_RELAY},
			&peer{node: "n", ip: netip.MustParseAddr("100.64.0.2"), path: v1.PathType_PATH_TYPE_WIREGUARD_RELAY, key: kk}},
		{"underlay", &v1.Peer{Node: "n", BackboneIp: "100.64.0.2", PathType: v1.PathType_PATH_TYPE_UNDERLAY, Endpoint: "10.0.0.2"},
			&peer{node: "n", ip: netip.MustParseAddr("100.64.0.2"), path: v1.PathType_PATH_TYPE_UNDERLAY, via: netip.MustParseAddr("10.0.0.2")}},
		{"underlay without next hop", &v1.Peer{Node: "n", BackboneIp: "100.64.0.2", PathType: v1.PathType_PATH_TYPE_UNDERLAY}, nil},
		{"IPv6 backbone", &v1.Peer{Node: "n", BackboneIp: "fd00::2", PublicKey: k, PathType: v1.PathType_PATH_TYPE_WIREGUARD_DIRECT}, nil},
		{"bad key", &v1.Peer{Node: "n", BackboneIp: "100.64.0.2", PublicKey: "x", PathType: v1.PathType_PATH_TYPE_WIREGUARD_DIRECT}, nil},
		{"no path", &v1.Peer{Node: "n", BackboneIp: "100.64.0.2", PublicKey: k}, nil},
		{"bad candidate", &v1.Peer{Node: "n", BackboneIp: "100.64.0.2", PublicKey: k, PathType: v1.PathType_PATH_TYPE_WIREGUARD_DIRECT,
			Candidates: []string{"10.0.0.2"}}, nil},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got, err := parsePeer(tt.in)
			if tt.want == nil {
				if err == nil {
					t.Fatalf("got %+v, want error", got)
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			if got.node != tt.want.node || got.ip != tt.want.ip || got.path != tt.want.path || got.key != tt.want.key ||
				got.endpoint != tt.want.endpoint || got.via != tt.want.via || got.keepalive != tt.want.keepalive ||
				!slices.Equal(got.candidates, tt.want.candidates) {
				t.Fatalf("got %+v, want %+v", got, tt.want)
			}
		})
	}
}

func TestWGConfig(t *testing.T) {
	k1, k2 := key(t), key(t)
	ip1 := netip.MustParseAddr("100.64.0.2")
	ep := netip.MustParseAddrPort("1.2.3.4:51820")
	roamed := netip.MustParseAddrPort("1.2.3.4:40000")
	wg := func(k wgtypes.Key, endpoint netip.AddrPort, ka bool) *peer {
		return &peer{node: "n", ip: ip1, path: v1.PathType_PATH_TYPE_WIREGUARD_DIRECT, key: k, endpoint: endpoint, keepalive: ka}
	}
	dev := func(k wgtypes.Key, endpoint netip.AddrPort, ka time.Duration) wgtypes.Peer {
		p := wgtypes.Peer{PublicKey: k, PersistentKeepaliveInterval: ka,
			AllowedIPs: []net.IPNet{{IP: ip1.AsSlice(), Mask: net.CIDRMask(32, 32)}}}
		if endpoint.IsValid() {
			p.Endpoint = net.UDPAddrFromAddrPort(endpoint)
		}
		return p
	}
	underlay := &peer{node: "n", ip: ip1, path: v1.PathType_PATH_TYPE_UNDERLAY, key: k1}

	tests := []struct {
		name string
		want []*peer
		have []wgtypes.Peer
		prev []*peer
		out  string // compact description of the changes
	}{
		{"new", []*peer{wg(k1, ep, true)}, nil, nil, "k1 allowed keepalive=25s endpoint=1.2.3.4:51820"},
		{"new without endpoint", []*peer{wg(k1, netip.AddrPort{}, false)}, nil, nil, "k1 allowed keepalive=0s"},
		{"unchanged", []*peer{wg(k1, ep, true)}, []wgtypes.Peer{dev(k1, ep, keepalive)}, []*peer{wg(k1, ep, true)}, ""},
		{"roamed stays", []*peer{wg(k1, ep, true)}, []wgtypes.Peer{dev(k1, roamed, keepalive)}, []*peer{wg(k1, ep, true)}, ""},
		{"endpoint changed by Manager", []*peer{wg(k1, roamed, true)}, []wgtypes.Peer{dev(k1, ep, keepalive)}, []*peer{wg(k1, ep, true)},
			"k1 endpoint=1.2.3.4:40000"},
		{"restart with other endpoint", []*peer{wg(k1, ep, true)}, []wgtypes.Peer{dev(k1, roamed, keepalive)}, nil, "k1 endpoint=1.2.3.4:51820"},
		{"restart unchanged", []*peer{wg(k1, ep, true)}, []wgtypes.Peer{dev(k1, ep, keepalive)}, nil, ""},
		{"learned endpoint kept", []*peer{wg(k1, netip.AddrPort{}, true)}, []wgtypes.Peer{dev(k1, roamed, keepalive)}, nil, ""},
		{"keepalive off", []*peer{wg(k1, ep, false)}, []wgtypes.Peer{dev(k1, ep, keepalive)}, []*peer{wg(k1, ep, true)}, "k1 keepalive=0s"},
		{"allowed IPs fixed", []*peer{wg(k1, ep, true)},
			[]wgtypes.Peer{{PublicKey: k1, Endpoint: net.UDPAddrFromAddrPort(ep), PersistentKeepaliveInterval: keepalive}}, nil, "k1 allowed"},
		{"removed", nil, []wgtypes.Peer{dev(k1, ep, 0)}, nil, "k1 remove"},
		{"key rotated", []*peer{wg(k2, ep, false)}, []wgtypes.Peer{dev(k1, ep, 0)}, nil, "k2 allowed keepalive=0s endpoint=1.2.3.4:51820,k1 remove"},
		{"switched to underlay", []*peer{underlay}, []wgtypes.Peer{dev(k1, ep, 0)}, []*peer{wg(k1, ep, false)}, "k1 remove"},
	}
	names := map[wgtypes.Key]string{k1: "k1", k2: "k2"}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var got []string
			for _, c := range wgConfig(tt.want, tt.have, tt.prev) {
				s := names[c.PublicKey]
				if c.Remove {
					s += " remove"
				}
				if c.ReplaceAllowedIPs {
					if len(c.AllowedIPs) != 1 || c.AllowedIPs[0].String() != "100.64.0.2/32" {
						t.Fatalf("allowed IPs %v", c.AllowedIPs)
					}
					s += " allowed"
				}
				if c.PersistentKeepaliveInterval != nil {
					s += " keepalive=" + c.PersistentKeepaliveInterval.String()
				}
				if c.Endpoint != nil {
					s += " endpoint=" + c.Endpoint.String()
				}
				got = append(got, s)
			}
			if s := strings.Join(got, ","); s != tt.out {
				t.Fatalf("got %q, want %q", s, tt.out)
			}
		})
	}
}

func TestRouteChanges(t *testing.T) {
	r := func(dst string, link int, gw string) netlink.Route {
		route := netlink.Route{Dst: &net.IPNet{IP: net.ParseIP(dst).To4(), Mask: net.CIDRMask(32, 32)}, LinkIndex: link,
			Src: net.ParseIP("100.64.0.1").To4(), Protocol: routeProtocol}
		if gw != "" {
			route.Gw = net.ParseIP(gw).To4()
		}
		return route
	}
	tests := []struct {
		name               string
		want, have         []netlink.Route
		replace, deleteDst []string
	}{
		{"same", []netlink.Route{r("100.64.0.2", 5, "")}, []netlink.Route{r("100.64.0.2", 5, "")}, nil, nil},
		{"new", []netlink.Route{r("100.64.0.2", 5, "")}, nil, []string{"100.64.0.2/32"}, nil},
		{"path changed", []netlink.Route{r("100.64.0.2", 3, "10.0.0.2")}, []netlink.Route{r("100.64.0.2", 5, "")}, []string{"100.64.0.2/32"}, nil},
		{"next hop changed", []netlink.Route{r("100.64.0.2", 3, "10.0.0.3")}, []netlink.Route{r("100.64.0.2", 3, "10.0.0.2")}, []string{"100.64.0.2/32"}, nil},
		{"stale", []netlink.Route{r("100.64.0.2", 5, "")}, []netlink.Route{r("100.64.0.2", 5, ""), r("100.64.0.3", 5, "")}, nil, []string{"100.64.0.3/32"}},
		{"all gone", nil, []netlink.Route{r("100.64.0.2", 5, "")}, nil, []string{"100.64.0.2/32"}},
	}
	dsts := func(rs []netlink.Route) []string {
		var out []string
		for _, r := range rs {
			out = append(out, r.Dst.String())
		}
		return out
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			replace, del := routeChanges(tt.want, tt.have)
			if !slices.Equal(dsts(replace), tt.replace) || !slices.Equal(dsts(del), tt.deleteDst) {
				t.Fatalf("replace %v delete %v, want %v %v", dsts(replace), dsts(del), tt.replace, tt.deleteDst)
			}
		})
	}
}
