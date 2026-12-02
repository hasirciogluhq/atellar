package backbone

import (
	"bytes"
	"net"
	"net/netip"
	"testing"
	"time"
)

func TestRelayForward(t *testing.T) {
	ap := netip.MustParseAddrPort
	t0 := time.Now()
	type step struct {
		src  string
		dst  string // "" = dropped or not yet learned
		wait time.Duration
	}
	tests := []struct {
		name  string
		a, b  string
		steps []step
	}{
		{"distinct IPs", "1.1.1.1", "2.2.2.2", []step{
			{"1.1.1.1:51820", "", 0}, // B not learned yet
			{"2.2.2.2:51820", "1.1.1.1:51820", 0},
			{"1.1.1.1:51820", "2.2.2.2:51820", 0},
			{"3.3.3.3:51820", "", 0}, // stranger
		}},
		{"NAT rebinding", "1.1.1.1", "2.2.2.2", []step{
			{"1.1.1.1:51820", "", 0},
			{"2.2.2.2:51820", "1.1.1.1:51820", 0},
			{"1.1.1.1:40000", "2.2.2.2:51820", 0},
			{"2.2.2.2:51820", "1.1.1.1:40000", 0},
		}},
		{"one NAT", "1.1.1.1", "1.1.1.1", []step{
			{"1.1.1.1:1000", "", 0},
			{"1.1.1.1:2000", "1.1.1.1:1000", time.Second},
			{"1.1.1.1:1000", "1.1.1.1:2000", time.Second},
			{"1.1.1.1:2000", "1.1.1.1:1000", time.Second},
		}},
		{"one NAT rebinding heals", "1.1.1.1", "1.1.1.1", []step{
			{"1.1.1.1:1000", "", 0},
			{"1.1.1.1:2000", "1.1.1.1:1000", time.Second}, // 2000 is now the most recent
			{"1.1.1.1:1000", "1.1.1.1:2000", time.Second}, // 1000 is now the most recent
			// 2000 rebinds to 3000 and replaces the longer silent endpoint, 2000.
			{"1.1.1.1:3000", "1.1.1.1:1000", time.Second},
			{"1.1.1.1:1000", "1.1.1.1:3000", time.Second},
		}},
		{"one NAT wrong guess heals", "1.1.1.1", "1.1.1.1", []step{
			{"1.1.1.1:1000", "", 0},
			{"1.1.1.1:2000", "1.1.1.1:1000", time.Second}, // 1000 silent longer
			// 2000 rebinds to 3000 but replaces 1000, the longer silent one.
			{"1.1.1.1:3000", "1.1.1.1:2000", time.Second},
			// 1000 is unknown again and replaces 2000, the stale endpoint.
			{"1.1.1.1:1000", "1.1.1.1:3000", time.Second},
			{"1.1.1.1:3000", "1.1.1.1:1000", time.Second},
		}},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			r := &relay{slots: [2]slot{{ip: netip.MustParseAddr(tt.a)}, {ip: netip.MustParseAddr(tt.b)}}}
			now := t0
			for i, s := range tt.steps {
				now = now.Add(s.wait)
				dst, ok := r.forward(ap(s.src), now)
				if s.dst == "" && ok || s.dst != "" && (!ok || dst != ap(s.dst)) {
					t.Fatalf("step %d: %s -> %s %v, want %q", i, s.src, dst, ok, s.dst)
				}
			}
		})
	}
}

// TestServeRelay relays between two sockets behind one IP (loopback): the
// endpoints are told apart by port and payloads pass unchanged.
func TestServeRelay(t *testing.T) {
	srv := listen(t)
	lo := netip.MustParseAddr("127.0.0.1")
	go serveRelay(srv, &relay{slots: [2]slot{{ip: lo}, {ip: lo}}})
	a, b := listen(t), listen(t)
	send := func(from *net.UDPConn, msg string) {
		if _, err := from.WriteToUDPAddrPort([]byte(msg), loopback(srv)); err != nil {
			t.Fatal(err)
		}
	}
	recv := func(name string, c *net.UDPConn, want string) {
		buf := make([]byte, 64)
		_ = c.SetReadDeadline(time.Now().Add(time.Second))
		n, from, err := c.ReadFromUDPAddrPort(buf)
		if err != nil || !bytes.Equal(buf[:n], []byte(want)) || unmap(from) != loopback(srv) {
			t.Fatalf("%s got %q from %s, err %v; want %q", name, buf[:n], from, err, want)
		}
	}
	send(a, "hello from a") // learns a, nothing to forward to
	time.Sleep(50 * time.Millisecond)
	send(b, "\x04ciphertext\x00\xff")
	recv("a", a, "\x04ciphertext\x00\xff")
	send(a, "\x01reply")
	recv("b", b, "\x01reply")
}
