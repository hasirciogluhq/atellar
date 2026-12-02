package backbone

import (
	"errors"
	"fmt"
	"net"
	"net/netip"
	"time"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

// relayKey identifies a relay session; a session whose IPs change is a new
// session on the same port.
type relayKey struct {
	port uint16
	a, b netip.Addr
}

// SetRelays makes the node relay exactly sessions: each listens on its UDP
// port and copies WireGuard packets between the two nodes as they are.
func (b *Backbone) SetRelays(sessions []*v1.RelaySession) error {
	var errs []error
	want := map[relayKey]bool{}
	for _, s := range sessions {
		ipA, errA := netip.ParseAddr(s.GetAIp())
		ipB, errB := netip.ParseAddr(s.GetBIp())
		if errA != nil || errB != nil || s.GetPort() == 0 || s.GetPort() > 65535 {
			errs = append(errs, fmt.Errorf("invalid relay session %v", s))
			continue
		}
		want[relayKey{uint16(s.GetPort()), ipA.Unmap(), ipB.Unmap()}] = true
	}

	b.mu.Lock()
	defer b.mu.Unlock()
	// Stale sessions first: a changed session reuses its port.
	for k, conn := range b.relays {
		if !want[k] {
			conn.Close()
			delete(b.relays, k)
		}
	}
	for k := range want {
		if b.relays[k] != nil {
			continue
		}
		conn, err := listenUDP(k.port)
		if err != nil {
			errs = append(errs, fmt.Errorf("relay session %d: %w", k.port, err))
			continue
		}
		b.relays[k] = conn
		b.running.Go(func() { serveRelay(conn, &relay{slots: [2]slot{{ip: k.a}, {ip: k.b}}}) })
	}
	return errors.Join(errs...)
}

// serveRelay copies packets between the two nodes of a session, from the
// local address they arrived on (the relay address both nodes use).
func serveRelay(conn *net.UDPConn, r *relay) {
	buf, oob := make([]byte, 1<<16), make([]byte, 128)
	for {
		n, oobn, _, src, err := conn.ReadMsgUDPAddrPort(buf, oob)
		if errors.Is(err, net.ErrClosed) {
			return
		}
		if err != nil {
			continue
		}
		if dst, ok := r.forward(unmap(src), time.Now()); ok {
			_, _, _ = conn.WriteMsgUDPAddrPort(buf[:n], replyOOB(oob[:oobn]), dst)
		}
	}
}

// relay is the state of one session: each node's source IP and the
// endpoint learned from its packets.
type relay struct {
	slots [2]slot
}

type slot struct {
	ip   netip.Addr
	from netip.AddrPort
	seen time.Time
}

// forward learns the sender of a packet from src and returns where to copy
// it. Packets from other IPs are dropped. A new port on a node's IP replaces
// its endpoint (NAT rebinding). When both nodes share one IP (behind one
// NAT) the new port replaces the empty or the longer silent endpoint; a
// wrong guess heals with the other node's next packet, which then replaces
// the stale one.
func (r *relay) forward(src netip.AddrPort, now time.Time) (netip.AddrPort, bool) {
	i := -1
	for j := range r.slots {
		s := &r.slots[j]
		if s.from == src {
			i = j
			break
		}
		if s.ip == src.Addr() && (i < 0 || s.seen.Before(r.slots[i].seen)) {
			i = j
		}
	}
	if i < 0 {
		return netip.AddrPort{}, false
	}
	r.slots[i].from, r.slots[i].seen = src, now
	dst := r.slots[1-i].from
	return dst, dst.IsValid()
}
