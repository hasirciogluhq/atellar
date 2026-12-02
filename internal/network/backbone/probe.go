package backbone

import (
	"encoding/binary"
	"errors"
	"math/rand/v2"
	"net"
	"net/netip"
	"time"

	"golang.zx2c4.com/wireguard/wgctrl/wgtypes"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

const (
	probeLen   = len(ProbeMagic) + 8
	probeEvery = 5 * time.Second
	// A target is reachable while one of its last three probes was answered.
	answeredWithin = 3 * probeEvery
)

// target is one address the node probes.
type target struct {
	nonce         uint64
	sent, replied time.Time
	rtt           time.Duration
}

func (t *target) answered(now time.Time) bool {
	return t != nil && !t.replied.IsZero() && now.Sub(t.replied) < answeredWithin
}

// probes are the addresses probed for p: its backbone IP, which measures the
// path itself (WireGuard, relay or underlay route), then its candidates over
// the underlay.
func (p *peer) probes() []netip.AddrPort {
	return append([]netip.AddrPort{netip.AddrPortFrom(p.ip, ProbePort)}, p.candidates...)
}

// setTargets keeps the probe state of targets still wanted and probes new
// ones right away. Called with b.mu held.
func (b *Backbone) setTargets() {
	targets := map[netip.AddrPort]*target{}
	now := time.Now()
	for _, p := range b.peers {
		for _, ap := range p.probes() {
			t := b.targets[ap]
			if t == nil {
				t = &target{}
				b.send(ap, t, now)
			}
			targets[ap] = t
		}
	}
	b.targets = targets
}

// send probes ap with a fresh random nonce. Called with b.mu held.
func (b *Backbone) send(ap netip.AddrPort, t *target, now time.Time) {
	t.nonce, t.sent = rand.Uint64(), now
	// Errors (no route, no WireGuard endpoint yet) show as missing replies.
	_, _ = b.prober.WriteToUDPAddrPort(binary.BigEndian.AppendUint64([]byte(ProbeMagic), t.nonce), ap)
}

func (b *Backbone) probeLoop() {
	tick := time.NewTicker(probeEvery)
	defer tick.Stop()
	for {
		select {
		case <-b.done:
			return
		case <-tick.C:
		}
		now := time.Now()
		b.mu.Lock()
		for ap, t := range b.targets {
			b.send(ap, t, now)
		}
		b.mu.Unlock()
	}
}

// readProbes takes the replies to the node's probes: the first echo of the
// current nonce from the probed address counts.
func (b *Backbone) readProbes() {
	buf := make([]byte, probeLen+1)
	for {
		n, from, err := b.prober.ReadFromUDPAddrPort(buf)
		if errors.Is(err, net.ErrClosed) {
			return
		}
		if err != nil || n != probeLen || string(buf[:len(ProbeMagic)]) != ProbeMagic {
			continue
		}
		now := time.Now()
		b.mu.Lock()
		if t := b.targets[unmap(from)]; t != nil && t.replied.Before(t.sent) &&
			t.nonce == binary.BigEndian.Uint64(buf[len(ProbeMagic):n]) {
			t.replied, t.rtt = now, now.Sub(t.sent)
		}
		b.mu.Unlock()
	}
}

// serveProbes echoes every probe back to its sender, from the address it was
// sent to.
func serveProbes(conn *net.UDPConn) {
	buf, oob := make([]byte, probeLen+1), make([]byte, 128)
	for {
		n, oobn, _, from, err := conn.ReadMsgUDPAddrPort(buf, oob)
		if errors.Is(err, net.ErrClosed) {
			return
		}
		if err == nil && n == probeLen && string(buf[:len(ProbeMagic)]) == ProbeMagic {
			_, _, _ = conn.WriteMsgUDPAddrPort(buf[:n], replyOOB(oob[:oobn]), from)
		}
	}
}

// health builds the peer states. The observed endpoint is only reported for
// direct paths: through a relay it is the relay, over an underlay a private
// address, neither of which is a NAT mapping other nodes could use.
func health(peers []*peer, targets map[netip.AddrPort]*target, endpoints map[wgtypes.Key]netip.AddrPort, now time.Time) []*v1.PeerState {
	out := make([]*v1.PeerState, 0, len(peers))
	for _, p := range peers {
		probes := p.probes()
		s := &v1.PeerState{Node: p.node}
		if t := targets[probes[0]]; t.answered(now) {
			s.Up, s.RttMicros = true, t.rtt.Microseconds()
		}
		if ep, ok := endpoints[p.key]; ok && p.path == v1.PathType_PATH_TYPE_WIREGUARD_DIRECT {
			s.ObservedEndpoint = ep.String()
		}
		for _, c := range probes[1:] {
			if targets[c].answered(now) {
				s.Reachable = append(s.Reachable, c.String())
			}
		}
		out = append(out, s)
	}
	return out
}
