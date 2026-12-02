package agent

import (
	"context"
	"errors"
	"net"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"testing"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

func TestProberCheck(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/ok":
		case "/moved":
			http.Redirect(w, r, "/elsewhere", http.StatusFound)
		default:
			w.WriteHeader(http.StatusServiceUnavailable)
		}
	}))
	defer srv.Close()
	ap := netip.MustParseAddrPort(srv.Listener.Addr().String())
	port := int32(ap.Port())
	closed, _ := net.Listen("tcp", "127.0.0.1:0")
	closedPort := closed.Addr().(*net.TCPAddr).Port
	closed.Close()

	pr := prober{
		addr: ap.Addr(),
		exec: func(_ context.Context, cmd []string) (int, error) {
			if cmd[0] == "broken" {
				return 0, errors.New("no such task")
			}
			return len(cmd) - 1, nil // exit code = number of arguments
		},
		dial: (&net.Dialer{}).DialContext,
	}
	httpProbe := func(path string) *v1.Probe {
		return &v1.Probe{Handler: &v1.Probe_Http{Http: &v1.HTTPGetAction{Path: path, Port: port}}}
	}
	tests := []struct {
		name  string
		probe *v1.Probe
		ok    bool
	}{
		{"exec success", &v1.Probe{Handler: &v1.Probe_Exec{Exec: &v1.ExecAction{Command: []string{"true"}}}}, true},
		{"exec non-zero", &v1.Probe{Handler: &v1.Probe_Exec{Exec: &v1.ExecAction{Command: []string{"false", "x"}}}}, false},
		{"exec error", &v1.Probe{Handler: &v1.Probe_Exec{Exec: &v1.ExecAction{Command: []string{"broken"}}}}, false},
		{"tcp open", &v1.Probe{Handler: &v1.Probe_Tcp{Tcp: &v1.TCPSocketAction{Port: port}}}, true},
		{"tcp closed", &v1.Probe{Handler: &v1.Probe_Tcp{Tcp: &v1.TCPSocketAction{Port: int32(closedPort)}}}, false},
		{"http 200", httpProbe("/ok"), true},
		{"http redirect", httpProbe("/moved"), true},
		{"http 503", httpProbe("/down"), false},
		{"no handler", &v1.Probe{}, false},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			if err := pr.check(context.Background(), tt.probe); (err == nil) != tt.ok {
				t.Fatalf("check = %v, want ok=%v", err, tt.ok)
			}
		})
	}
}

func TestProbeTracker(t *testing.T) {
	fail := errors.New("fail")
	tr := &probeTracker{probe: &v1.Probe{FailureThreshold: 2}}
	steps := []struct {
		err  error
		want probeResult
	}{
		{fail, probePending}, {nil, probeOK}, {fail, probeOK}, {fail, probeFailed}, {nil, probeOK},
	}
	for i, s := range steps {
		if got := tr.observe(s.err); got != s.want {
			t.Fatalf("step %d: %v, want %v", i, got, s.want)
		}
	}
}
