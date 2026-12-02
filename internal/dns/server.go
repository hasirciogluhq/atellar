// Package dns is the node's namespace-aware DNS server. Containers ask
// 169.254.1.53 / fd00:a7e1::53; names in the cluster domain resolve in the
// asking container's namespace, everything else goes to the node's
// upstream resolvers.
package dns

import (
	"context"
	"errors"
	"fmt"
	"io/fs"
	"log/slog"
	"net"
	"net/netip"
	"sync"
	"sync/atomic"
	"time"

	"github.com/miekg/dns"
	"golang.org/x/net/ipv4"
	"golang.org/x/net/ipv6"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/network/datapath"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

// The server's addresses; the agent puts them on every VRF device.
var (
	addr4 = netip.MustParseAddr("169.254.1.53")
	addr6 = netip.MustParseAddr("fd00:a7e1::53")
)

// timeout bounds one upstream exchange and an idle TCP connection.
const timeout = 2 * time.Second

// resolvConfs are read in order: systemd-resolved's list of the real
// upstreams first, so queries skip its local stub.
var resolvConfs = []string{"/run/systemd/resolve/resolv.conf", "/etc/resolv.conf"}

type Config struct {
	Domain string // cluster domain, such as atellar.internal
	PinDir string // where the agent pins the datapath maps
}

type server struct {
	domain    string // lowercase, fully qualified
	upstreams []string
	endpoints *datapath.Endpoints
	peers     *peers
	records   atomic.Pointer[records] // nil until the first snapshot
	log       *slog.Logger
}

// Run serves DNS until ctx ends, following the records of the Manager in
// w. The last records keep being served while the Manager is unreachable.
func Run(ctx context.Context, cfg Config, w *stream.Workload, log *slog.Logger) error {
	ups, err := upstreams(resolvConfs...)
	if err != nil {
		return err
	}
	eps, err := datapath.OpenEndpoints(cfg.PinDir)
	if err != nil {
		return fmt.Errorf("open the agent's endpoints map: %w", err)
	}
	defer eps.Close()
	s := &server{domain: dns.CanonicalName(cfg.Domain), upstreams: ups, endpoints: eps, log: log}
	socks, err := s.listen(ctx)
	if err != nil {
		return err
	}
	log.Info("dns serving", "domain", s.domain, "upstreams", ups)
	sctx, cancel := context.WithCancelCause(ctx)
	defer cancel(nil)
	go func() { cancel(s.follow(sctx, w)) }()
	s.serve(sctx, socks)
	if ctx.Err() != nil {
		return nil
	}
	return context.Cause(sctx)
}

// follow keeps the records in sync with the Manager. After a reconnect the
// old records stay until the new snapshot is complete.
func (s *server) follow(ctx context.Context, w *stream.Workload) error {
	m := stream.NewMirror()
	return w.Subscribe(ctx, s.log, []string{"namespaces", "dns_records"}, nil, m.Reset, func(u *v1.WorkloadUpdate) {
		wasSynced := m.Synced()
		changed := len(m.Apply(u.GetChanges())) > 0
		if !m.Synced() || (wasSynced && !changed) {
			return
		}
		s.records.Store(index(m.Items()))
		if !wasSynced {
			s.log.Info("dns records synced", "items", len(m.Items()))
		}
	})
}

// upstreams returns the nameservers of the first resolv.conf that exists,
// without the server's own addresses. Loopback resolvers stay: the server
// runs in the host network namespace and reaches them.
func upstreams(paths ...string) ([]string, error) {
	for _, path := range paths {
		cfg, err := dns.ClientConfigFromFile(path)
		if errors.Is(err, fs.ErrNotExist) {
			continue
		}
		if err != nil {
			return nil, err
		}
		var out []string
		for _, ns := range cfg.Servers {
			if a, err := netip.ParseAddr(ns); err == nil && a != addr4 && a != addr6 {
				out = append(out, net.JoinHostPort(ns, cfg.Port))
			}
		}
		if len(out) == 0 {
			return nil, fmt.Errorf("%s has no upstream nameserver", path)
		}
		return out, nil
	}
	return nil, fmt.Errorf("none of %v exists", paths)
}

// handle answers one query from a container of namespace asker (0 when
// the asker is not a known container).
//
// Unknown askers get REFUSED for the cluster domain, since their namespace
// is unknown, but other names are forwarded: only processes on this node
// can reach the server (its addresses are local to the VRFs only), and
// they can reach the upstreams anyway.
func (s *server) handle(ctx context.Context, req *dns.Msg, asker uint32, network string) *dns.Msg {
	resp := new(dns.Msg)
	switch {
	case req.Opcode != dns.OpcodeQuery:
		return resp.SetRcode(req, dns.RcodeNotImplemented)
	case len(req.Question) != 1:
		return resp.SetRcode(req, dns.RcodeFormatError)
	}
	q := req.Question[0]
	name, ok := relative(s.domain, q.Name)
	if !ok {
		return s.forward(ctx, req, network)
	}
	resp.SetReply(req)
	resp.Authoritative = true
	if req.IsEdns0() != nil {
		resp.SetEdns0(dns.DefaultMsgSize, false)
	}
	r := s.records.Load()
	switch {
	case asker == 0:
		resp.Rcode = dns.RcodeRefused
	case r == nil:
		resp.Rcode = dns.RcodeServerFailure
	default:
		e, ok := r.lookup(asker, name)
		if !ok {
			resp.Rcode = dns.RcodeNameError
		}
		resp.Answer = answers(q, e)
	}
	return resp
}

// forward asks the upstreams in order over the transport the query came
// on, so a truncated UDP answer makes the client retry over TCP.
func (s *server) forward(ctx context.Context, req *dns.Msg, network string) *dns.Msg {
	c := &dns.Client{Net: network, Timeout: timeout}
	for _, u := range s.upstreams {
		if resp, _, err := c.ExchangeContext(ctx, req, u); err == nil {
			return resp
		}
	}
	return new(dns.Msg).SetRcode(req, dns.RcodeServerFailure)
}

// packetConn reads queries with the interface they arrived on and the
// address they were sent to, and answers from that address through that
// interface, so the reply is routed in the asker's VRF. For queries from
// a VRF the kernel reports the VRF slave (the container's host veth) in
// IP_PKTINFO / IPV6_PKTINFO, not the VRF device.
type packetConn interface {
	read(b []byte) (n, ifindex int, dst net.IP, src net.Addr, err error)
	write(b []byte, ifindex int, src net.IP, dst net.Addr) error
	Close() error
}

type udp4 struct{ *ipv4.PacketConn }

func (c udp4) read(b []byte) (int, int, net.IP, net.Addr, error) {
	n, cm, src, err := c.ReadFrom(b)
	if cm == nil {
		cm = &ipv4.ControlMessage{}
	}
	return n, cm.IfIndex, cm.Dst, src, err
}

func (c udp4) write(b []byte, ifindex int, src net.IP, dst net.Addr) error {
	_, err := c.WriteTo(b, &ipv4.ControlMessage{Src: src, IfIndex: ifindex}, dst)
	return err
}

type udp6 struct{ *ipv6.PacketConn }

func (c udp6) read(b []byte) (int, int, net.IP, net.Addr, error) {
	n, cm, src, err := c.ReadFrom(b)
	if cm == nil {
		cm = &ipv6.ControlMessage{}
	}
	return n, cm.IfIndex, cm.Dst, src, err
}

func (c udp6) write(b []byte, ifindex int, src net.IP, dst net.Addr) error {
	_, err := c.WriteTo(b, &ipv6.ControlMessage{Src: src, IfIndex: ifindex}, dst)
	return err
}

type sockets struct {
	udp []packetConn
	tcp []net.Listener
}

func (s *sockets) close() {
	for _, c := range s.udp {
		c.Close()
	}
	for _, l := range s.tcp {
		l.Close()
	}
}

// listen opens UDP and TCP sockets on both addresses, and the netlink
// socket that finds TCP peers, in the calling thread's network namespace.
func (s *server) listen(ctx context.Context) (*sockets, error) {
	p, err := newPeers()
	if err != nil {
		return nil, err
	}
	s.peers = p
	socks := &sockets{}
	lc := net.ListenConfig{Control: freebind}
	for _, a := range []netip.Addr{addr4, addr6} {
		family := "4"
		if a.Is6() {
			family = "6"
		}
		addr := netip.AddrPortFrom(a, 53).String()
		pc, err := lc.ListenPacket(ctx, "udp"+family, addr)
		if err == nil {
			if a.Is4() {
				c := ipv4.NewPacketConn(pc)
				socks.udp = append(socks.udp, udp4{c})
				err = c.SetControlMessage(ipv4.FlagDst|ipv4.FlagInterface, true)
			} else {
				c := ipv6.NewPacketConn(pc)
				socks.udp = append(socks.udp, udp6{c})
				err = c.SetControlMessage(ipv6.FlagDst|ipv6.FlagInterface, true)
			}
		}
		var l net.Listener
		if err == nil {
			l, err = lc.Listen(ctx, "tcp"+family, addr)
		}
		if err != nil {
			socks.close()
			p.close()
			return nil, err
		}
		socks.tcp = append(socks.tcp, l)
	}
	return socks, nil
}

// serve answers queries until ctx ends.
func (s *server) serve(ctx context.Context, socks *sockets) {
	go func() {
		<-ctx.Done()
		socks.close()
	}()
	var wg sync.WaitGroup
	for _, c := range socks.udp {
		wg.Go(func() { s.serveUDP(ctx, c) })
	}
	for _, l := range socks.tcp {
		wg.Go(func() { s.serveTCP(ctx, l) })
	}
	wg.Wait()
	s.peers.close()
}

func (s *server) serveUDP(ctx context.Context, c packetConn) {
	b := make([]byte, dns.MaxMsgSize)
	for {
		n, ifindex, dst, src, err := c.read(b)
		if err != nil {
			return
		}
		req := new(dns.Msg)
		if req.Unpack(b[:n]) != nil {
			continue
		}
		go func() {
			resp := s.handle(ctx, req, s.asker(ifindex, addrOf(src)), "udp")
			resp.Truncate(udpSize(req))
			if out, err := resp.Pack(); err == nil {
				_ = c.write(out, ifindex, dst, src)
			}
		}()
	}
}

// udpSize is the largest UDP answer the client accepts.
func udpSize(req *dns.Msg) int {
	if o := req.IsEdns0(); o != nil {
		return max(int(o.UDPSize()), dns.MinMsgSize)
	}
	return dns.MinMsgSize
}

func (s *server) serveTCP(ctx context.Context, l net.Listener) {
	for {
		c, err := l.Accept()
		if err != nil {
			return
		}
		go s.serveConn(ctx, c.(*net.TCPConn))
	}
}

func (s *server) serveConn(ctx context.Context, c *net.TCPConn) {
	defer c.Close()
	var asker uint32
	if ifindex, err := s.peers.veth(c); err == nil {
		asker = s.asker(ifindex, addrOf(c.RemoteAddr()))
	}
	conn := &dns.Conn{Conn: c}
	for {
		if c.SetDeadline(time.Now().Add(timeout)) != nil {
			return
		}
		req, err := conn.ReadMsg()
		if err != nil || conn.WriteMsg(s.handle(ctx, req, asker, "tcp")) != nil {
			return
		}
	}
}

func addrOf(a net.Addr) netip.Addr {
	switch a := a.(type) {
	case *net.UDPAddr:
		return a.AddrPort().Addr().Unmap()
	case *net.TCPAddr:
		return a.AddrPort().Addr().Unmap()
	}
	return netip.Addr{}
}
