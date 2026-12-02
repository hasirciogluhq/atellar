package backbone

import (
	"bytes"
	"net"
	"net/netip"
	"slices"
	"testing"
	"time"

	"golang.zx2c4.com/wireguard/wgctrl/wgtypes"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

func TestHealth(t *testing.T) {
	now := time.Now()
	k := key(t)
	bb := netip.MustParseAddr("100.64.0.2")
	bbProbe := netip.AddrPortFrom(bb, ProbePort)
	cand := netip.MustParseAddrPort("10.0.0.2:7474")
	mapped := netip.MustParseAddrPort("1.2.3.4:40000")
	fresh := &target{replied: now.Add(-time.Second), rtt: 1500 * time.Microsecond}
	stale := &target{replied: now.Add(-answeredWithin), rtt: time.Millisecond}
	ep := map[wgtypes.Key]netip.AddrPort{k: mapped}
	p := func(path v1.PathType) []*peer {
		return []*peer{{node: "n", ip: bb, path: path, key: k, candidates: []netip.AddrPort{cand, mapped}}}
	}

	tests := []struct {
		name    string
		peers   []*peer
		targets map[netip.AddrPort]*target
		want    *v1.PeerState
	}{
		{"up direct", p(v1.PathType_PATH_TYPE_WIREGUARD_DIRECT), map[netip.AddrPort]*target{bbProbe: fresh, cand: fresh},
			&v1.PeerState{Node: "n", Up: true, RttMicros: 1500, ObservedEndpoint: mapped.String(), Reachable: []string{cand.String()}}},
		{"never answered", p(v1.PathType_PATH_TYPE_WIREGUARD_DIRECT), map[netip.AddrPort]*target{bbProbe: {}},
			&v1.PeerState{Node: "n", ObservedEndpoint: mapped.String()}},
		{"stale", p(v1.PathType_PATH_TYPE_WIREGUARD_DIRECT), map[netip.AddrPort]*target{bbProbe: stale, cand: stale},
			&v1.PeerState{Node: "n", ObservedEndpoint: mapped.String()}},
		{"relay hides endpoint", p(v1.PathType_PATH_TYPE_WIREGUARD_RELAY), map[netip.AddrPort]*target{bbProbe: fresh},
			&v1.PeerState{Node: "n", Up: true, RttMicros: 1500}},
		{"underlay", p(v1.PathType_PATH_TYPE_UNDERLAY), map[netip.AddrPort]*target{bbProbe: fresh, cand: fresh},
			&v1.PeerState{Node: "n", Up: true, RttMicros: 1500, Reachable: []string{cand.String()}}},
		{"candidate only", p(v1.PathType_PATH_TYPE_WIREGUARD_UNDERLAY), map[netip.AddrPort]*target{cand: fresh},
			&v1.PeerState{Node: "n", Reachable: []string{cand.String()}}},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := health(tt.peers, tt.targets, ep, now)
			if len(got) != 1 {
				t.Fatalf("got %d states", len(got))
			}
			g := got[0]
			if g.Node != tt.want.Node || g.Up != tt.want.Up || g.RttMicros != tt.want.RttMicros ||
				g.ObservedEndpoint != tt.want.ObservedEndpoint || !slices.Equal(g.Reachable, tt.want.Reachable) {
				t.Fatalf("got %v, want %v", g, tt.want)
			}
		})
	}
}

func listen(t *testing.T) *net.UDPConn {
	t.Helper()
	c, err := listenUDP(0)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { c.Close() })
	return c
}

func loopback(c *net.UDPConn) netip.AddrPort {
	return netip.AddrPortFrom(netip.MustParseAddr("127.0.0.1"), uint16(c.LocalAddr().(*net.UDPAddr).Port))
}

func TestServeProbes(t *testing.T) {
	srv := listen(t)
	go serveProbes(srv)
	client := listen(t)
	tests := []struct {
		name string
		msg  []byte
		echo bool
	}{
		{"probe", []byte(ProbeMagic + "12345678"), true},
		{"short", []byte(ProbeMagic + "1234567"), false},
		{"long", []byte(ProbeMagic + "123456789"), false},
		{"other magic", []byte("ATLX12345678"), false},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			if _, err := client.WriteToUDPAddrPort(tt.msg, loopback(srv)); err != nil {
				t.Fatal(err)
			}
			buf := make([]byte, 64)
			_ = client.SetReadDeadline(time.Now().Add(200 * time.Millisecond))
			n, from, err := client.ReadFromUDPAddrPort(buf)
			if !tt.echo {
				if err == nil {
					t.Fatalf("got reply %q", buf[:n])
				}
				return
			}
			if err != nil || !bytes.Equal(buf[:n], tt.msg) || unmap(from) != loopback(srv) {
				t.Fatalf("reply %q from %s, err %v", buf[:n], from, err)
			}
		})
	}
}

func TestProbeRoundTrip(t *testing.T) {
	srv := listen(t)
	go serveProbes(srv)
	b := &Backbone{prober: listen(t), targets: map[netip.AddrPort]*target{}}
	go b.readProbes()
	ap := loopback(srv)
	tg := &target{}
	b.mu.Lock()
	b.targets[ap] = tg
	b.send(ap, tg, time.Now())
	b.mu.Unlock()
	deadline := time.Now().Add(2 * time.Second)
	for {
		b.mu.Lock()
		ok, rtt := tg.answered(time.Now()), tg.rtt
		b.mu.Unlock()
		if ok {
			if rtt <= 0 {
				t.Fatalf("rtt %s", rtt)
			}
			return
		}
		if time.Now().After(deadline) {
			t.Fatal("probe not answered")
		}
		time.Sleep(10 * time.Millisecond)
	}
}
