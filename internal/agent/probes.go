package agent

import (
	"context"
	"fmt"
	"net"
	"net/http"
	"net/netip"
	"strconv"
	"time"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

// Probe defaults, as in the API docs.
const (
	defaultPeriod    = 10 * time.Second
	defaultTimeout   = time.Second
	defaultThreshold = 3
)

// prober runs a container's probes. exec runs a command in the container;
// dial reaches the container's address (through its routing domain).
type prober struct {
	addr netip.Addr
	exec func(ctx context.Context, cmd []string) (int, error)
	dial func(ctx context.Context, network, addr string) (net.Conn, error)
}

// check runs one probe attempt.
func (pr prober) check(ctx context.Context, p *v1.Probe) error {
	ctx, cancel := context.WithTimeout(ctx, timeoutOf(p))
	defer cancel()
	switch h := p.GetHandler().(type) {
	case *v1.Probe_Exec:
		code, err := pr.exec(ctx, h.Exec.GetCommand())
		if err != nil {
			return err
		}
		if code != 0 {
			return fmt.Errorf("exit code %d", code)
		}
		return nil
	case *v1.Probe_Tcp:
		c, err := pr.dial(ctx, "tcp", pr.hostPort(h.Tcp.GetPort()))
		if err != nil {
			return err
		}
		return c.Close()
	case *v1.Probe_Http:
		client := &http.Client{
			Transport: &http.Transport{DialContext: pr.dial, DisableKeepAlives: true},
			// A redirect counts as success; it is not followed.
			CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
		}
		req, err := http.NewRequestWithContext(ctx, http.MethodGet, "http://"+pr.hostPort(h.Http.GetPort())+h.Http.GetPath(), nil)
		if err != nil {
			return err
		}
		res, err := client.Do(req)
		if err != nil {
			return err
		}
		res.Body.Close()
		if res.StatusCode < 200 || res.StatusCode >= 400 {
			return fmt.Errorf("HTTP status %d", res.StatusCode)
		}
		return nil
	}
	return fmt.Errorf("probe without a handler")
}

func (pr prober) hostPort(port int32) string {
	return net.JoinHostPort(pr.addr.String(), strconv.Itoa(int(port)))
}

func timeoutOf(p *v1.Probe) time.Duration {
	if s := p.GetTimeoutSeconds(); s > 0 {
		return time.Duration(s) * time.Second
	}
	return defaultTimeout
}

func periodOf(p *v1.Probe) time.Duration {
	if s := p.GetPeriodSeconds(); s > 0 {
		return time.Duration(s) * time.Second
	}
	return defaultPeriod
}

func thresholdOf(p *v1.Probe) int {
	if n := p.GetFailureThreshold(); n > 0 {
		return int(n)
	}
	return defaultThreshold
}

// probeResult is the outcome of a probe over time.
type probeResult int

const (
	probePending probeResult = iota // not decided yet
	probeOK
	probeFailed // failed failureThreshold times in a row
)

// probeTracker counts consecutive results of one probe.
type probeTracker struct {
	probe    *v1.Probe
	failures int
	result   probeResult
}

// observe records one attempt; one success is enough, failures must repeat.
func (t *probeTracker) observe(err error) probeResult {
	if err == nil {
		t.failures, t.result = 0, probeOK
	} else if t.failures++; t.failures >= thresholdOf(t.probe) {
		t.result = probeFailed
	}
	return t.result
}
