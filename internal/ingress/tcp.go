package ingress

import (
	"context"
	"encoding/binary"
	"errors"
	"io"
	"net"
	"net/netip"
	"strconv"
	"time"
)

// syncTCP listens on the port of every TCP route and closes listeners of
// removed routes. A port that cannot be opened is tried again on the next
// pass.
func (s *server) syncTCP() {
	t := s.table.Load()
	for port, ln := range s.tcp {
		if t.tcp[port] == nil {
			ln.Close()
			delete(s.tcp, port)
		}
	}
	for port := range t.tcp {
		if s.tcp[port] != nil {
			continue
		}
		ln, err := net.Listen("tcp", ":"+strconv.Itoa(port))
		if err != nil {
			s.log.Warn("ingress: tcp listen", "port", port, "err", err)
			continue
		}
		s.tcp[port] = ln
		go s.serveTCP(ln, port)
	}
}

func (s *server) serveTCP(ln net.Listener, port int) {
	for {
		c, err := ln.Accept()
		if errors.Is(err, net.ErrClosed) {
			return
		}
		if err != nil {
			s.log.Warn("ingress: tcp accept", "port", port, "err", err)
			time.Sleep(100 * time.Millisecond)
			continue
		}
		go s.forward(c.(*net.TCPConn), port)
	}
}

type halfConn interface {
	net.Conn
	CloseWrite() error
}

// forward splices a client connection to a backend of the port's route,
// after a PROXY protocol header when the route asks for one.
func (s *server) forward(c *net.TCPConn, port int) {
	defer c.Close()
	rt := s.table.Load().tcp[port]
	if rt == nil {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	b, err := s.dial(ctx, rt)
	cancel()
	if err != nil {
		s.log.Debug("ingress: tcp dial", "port", port, "err", err)
		return
	}
	defer b.Close()
	if rt.proxyProtocol {
		src := c.RemoteAddr().(*net.TCPAddr).AddrPort()
		dst := c.LocalAddr().(*net.TCPAddr).AddrPort()
		if _, err := b.Write(proxyHeader(src, dst)); err != nil {
			return
		}
	}
	splice(c, b.(halfConn), rt.timeout)
}

// splice copies both ways and passes half closes on. Both connections are
// closed after idle without data in either direction.
func splice(a, b halfConn, idle time.Duration) {
	timer := time.AfterFunc(idle, func() { a.Close(); b.Close() })
	defer timer.Stop()
	pipe := func(dst halfConn, src io.Reader) {
		buf := make([]byte, 32<<10)
		for {
			n, err := src.Read(buf)
			if n > 0 {
				timer.Reset(idle)
				if _, werr := dst.Write(buf[:n]); werr != nil {
					break
				}
			}
			if err != nil {
				break
			}
		}
		dst.CloseWrite()
	}
	done := make(chan struct{})
	go func() {
		pipe(b, a)
		close(done)
	}()
	pipe(a, b)
	<-done
}

// proxySignature starts every PROXY protocol v2 header.
var proxySignature = []byte("\r\n\r\n\x00\r\nQUIT\n")

// proxyHeader is a PROXY protocol v2 header for a TCP connection from src
// to dst. Mixed families are sent as IPv6 with IPv4-mapped addresses.
func proxyHeader(src, dst netip.AddrPort) []byte {
	sa, da := src.Addr().Unmap(), dst.Addr().Unmap()
	h := append([]byte{}, proxySignature...)
	if sa.Is4() && da.Is4() {
		h = append(h, 0x21, 0x11, 0, 12) // v2 PROXY, TCP over IPv4, 12 address bytes
	} else {
		sa, da = netip.AddrFrom16(sa.As16()), netip.AddrFrom16(da.As16())
		h = append(h, 0x21, 0x21, 0, 36) // v2 PROXY, TCP over IPv6, 36 address bytes
	}
	h = append(h, sa.AsSlice()...)
	h = append(h, da.AsSlice()...)
	h = binary.BigEndian.AppendUint16(h, src.Port())
	return binary.BigEndian.AppendUint16(h, dst.Port())
}
