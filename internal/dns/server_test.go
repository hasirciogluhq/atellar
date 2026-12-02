package dns

import (
	"context"
	"io"
	"log/slog"
	"net"
	"os"
	"path/filepath"
	"slices"
	"testing"

	"github.com/miekg/dns"
)

// upstream starts a resolver on 127.0.0.1 (UDP and TCP on one port) that
// answers every A query with 198.51.100.1 over UDP and 198.51.100.2 over
// TCP.
func upstream(t *testing.T) string {
	t.Helper()
	pc, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	l, err := net.Listen("tcp", pc.LocalAddr().String())
	if err != nil {
		t.Fatal(err)
	}
	h := dns.HandlerFunc(func(w dns.ResponseWriter, req *dns.Msg) {
		resp := new(dns.Msg).SetReply(req)
		a := "198.51.100.1"
		if _, ok := w.RemoteAddr().(*net.TCPAddr); ok {
			a = "198.51.100.2"
		}
		resp.Answer = []dns.RR{&dns.A{Hdr: dns.RR_Header{Name: req.Question[0].Name, Rrtype: dns.TypeA, Class: dns.ClassINET, Ttl: 60}, A: net.ParseIP(a)}}
		_ = w.WriteMsg(resp)
	})
	for _, srv := range []*dns.Server{{PacketConn: pc, Handler: h}, {Listener: l, Handler: h}} {
		go func() { _ = srv.ActivateAndServe() }()
		t.Cleanup(func() { _ = srv.Shutdown() })
	}
	return pc.LocalAddr().String()
}

func TestHandle(t *testing.T) {
	up := upstream(t)
	s := &server{domain: "atellar.internal.", upstreams: []string{up}, log: slog.New(slog.NewTextHandler(io.Discard, nil))}
	s.records.Store(index(testItems()))
	unsynced := &server{domain: s.domain, upstreams: s.upstreams, log: s.log}
	down := &server{domain: s.domain, upstreams: []string{"127.0.0.1:1"}, log: s.log}
	down.records.Store(index(testItems()))

	tests := []struct {
		desc    string
		s       *server
		asker   uint32
		name    string
		qtype   uint16
		network string
		rcode   int
		answers []string
	}{
		{"A same namespace", s, nsA, "web.atellar.internal.", dns.TypeA, "udp", dns.RcodeSuccess, []string{"192.0.2.10"}},
		{"AAAA same namespace", s, nsA, "web.atellar.internal.", dns.TypeAAAA, "udp", dns.RcodeSuccess, []string{"2001:db8::10"}},
		{"case insensitive", s, nsB, "WEB.Atellar.INTERNAL.", dns.TypeA, "udp", dns.RcodeSuccess, []string{"192.0.2.11"}},
		{"Private namespaces apart", s, nsP2, "web.atellar.internal.", dns.TypeA, "tcp", dns.RcodeSuccess, []string{"192.0.2.21"}},
		{"Default to Default", s, nsA, "web.b.atellar.internal.", dns.TypeAAAA, "udp", dns.RcodeSuccess, []string{"2001:db8::11"}},
		{"Default to Private", s, nsA, "web.p1.atellar.internal.", dns.TypeA, "udp", dns.RcodeNameError, nil},
		{"Private to Default", s, nsP1, "web.a.atellar.internal.", dns.TypeA, "udp", dns.RcodeNameError, nil},
		{"NODATA other type", s, nsA, "web.atellar.internal.", dns.TypeMX, "udp", dns.RcodeSuccess, nil},
		{"NODATA no addresses", s, nsB, "empty.atellar.internal.", dns.TypeA, "udp", dns.RcodeSuccess, nil},
		{"unknown name", s, nsA, "db.atellar.internal.", dns.TypeA, "udp", dns.RcodeNameError, nil},
		{"unknown asker in cluster domain", s, 0, "web.atellar.internal.", dns.TypeA, "udp", dns.RcodeRefused, nil},
		{"not synced yet", unsynced, nsA, "web.atellar.internal.", dns.TypeA, "udp", dns.RcodeServerFailure, nil},
		{"forwarded over UDP", s, nsA, "example.com.", dns.TypeA, "udp", dns.RcodeSuccess, []string{"198.51.100.1"}},
		{"forwarded over TCP", s, nsP1, "example.com.", dns.TypeA, "tcp", dns.RcodeSuccess, []string{"198.51.100.2"}},
		{"forwarded for unknown asker", s, 0, "example.com.", dns.TypeA, "udp", dns.RcodeSuccess, []string{"198.51.100.1"}},
		{"upstream down", down, nsA, "example.com.", dns.TypeA, "udp", dns.RcodeServerFailure, nil},
		{"cluster names without upstream", down, nsA, "web.atellar.internal.", dns.TypeA, "udp", dns.RcodeSuccess, []string{"192.0.2.10"}},
	}
	for _, tt := range tests {
		req := new(dns.Msg).SetQuestion(tt.name, tt.qtype)
		resp := tt.s.handle(context.Background(), req, tt.asker, tt.network)
		var got []string
		for _, rr := range resp.Answer {
			switch rr := rr.(type) {
			case *dns.A:
				got = append(got, rr.A.String())
			case *dns.AAAA:
				got = append(got, rr.AAAA.String())
			}
			if rr.Header().Name != tt.name {
				t.Errorf("%s: answer for %q", tt.desc, rr.Header().Name)
			}
		}
		if resp.Id != req.Id || resp.Rcode != tt.rcode || !slices.Equal(got, tt.answers) {
			t.Errorf("%s: got %s %v, want %s %v", tt.desc, dns.RcodeToString[resp.Rcode], got, dns.RcodeToString[tt.rcode], tt.answers)
		}
	}
}

func TestUpstreams(t *testing.T) {
	dir := t.TempDir()
	write := func(name, content string) string {
		p := filepath.Join(dir, name)
		if err := os.WriteFile(p, []byte(content), 0o600); err != nil {
			t.Fatal(err)
		}
		return p
	}
	resolved := write("resolved", "nameserver 192.0.2.1\nnameserver 2001:db8::1\n")
	stub := write("stub", "nameserver 127.0.0.53\nsearch example.com\n")
	cluster := write("cluster", "nameserver 169.254.1.53\nnameserver fd00:a7e1::53\n")
	missing := filepath.Join(dir, "missing")

	tests := []struct {
		desc  string
		paths []string
		want  []string
	}{
		{"first existing file wins", []string{resolved, stub}, []string{"192.0.2.1:53", "[2001:db8::1]:53"}},
		{"missing file skipped", []string{missing, stub}, []string{"127.0.0.53:53"}},
		{"own addresses skipped", []string{cluster}, nil},
		{"no file", []string{missing}, nil},
	}
	for _, tt := range tests {
		got, err := upstreams(tt.paths...)
		if !slices.Equal(got, tt.want) || (err == nil) != (tt.want != nil) {
			t.Errorf("%s: got %v, %v; want %v", tt.desc, got, err, tt.want)
		}
	}
}
