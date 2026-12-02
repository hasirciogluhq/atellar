package agent

import (
	"context"
	"errors"
	"fmt"
	"net"
	"net/netip"
	"os"
	"path/filepath"
	"time"

	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/agent/runtime"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

const (
	stopGrace = 10 * time.Second
	// Restart backoff doubles from backoffMin to backoffMax and resets once
	// a container ran for backoffReset.
	backoffMin   = time.Second
	backoffMax   = 5 * time.Minute
	backoffReset = 10 * time.Minute
	// retryEvery paces retries of a failed setup (network, image, mounts).
	retryEvery = 5 * time.Second
	keyLabel   = "atellar.io/key"
)

// containerRuntime is the runtime as the agent uses it (runtime.Client);
// tests use a fake.
type containerRuntime interface {
	Pull(ctx context.Context, image string) (string, error)
	Create(ctx context.Context, s runtime.Spec) (runtime.Task, error)
	Restart(ctx context.Context, id string) (runtime.Task, error)
	Start(ctx context.Context, id string) error
	Stop(ctx context.Context, id string, grace time.Duration) error
	Delete(ctx context.Context, id string) error
	List(ctx context.Context) ([]runtime.Info, error)
	Exits(ctx context.Context) <-chan runtime.Exit
	Exec(ctx context.Context, id string, cmd []string) (int, error)
}

// runtimeID is the containerd ID of a container: names are unique per
// namespace, and both only use [a-z0-9-].
func runtimeID(c *v1.Container) string {
	return c.GetMeta().GetNamespace() + "_" + c.GetMeta().GetName()
}

func containerKey(c *v1.Container) string { return stream.ObjectKey("containers", c) }

// supervisor runs one container for the lifetime of its desired spec: it
// creates it, restarts it per restart policy with backoff, runs its probes
// and reports its status; stopping it removes the container.
type supervisor struct {
	a     *Agent
	c     *v1.Container // desired; never modified
	ns    *v1.Namespace
	id    string
	exits chan runtime.Exit
	// remove asks the run loop to stop and clean up; done closes after.
	remove context.CancelFunc
	done   chan struct{}

	st       *v1.ContainerStatus // owned by the run loop
	cgroupID uint64
	started  time.Time // of the current task; older exits are stale
}

func (a *Agent) newSupervisor(c *v1.Container, ns *v1.Namespace) *supervisor {
	ctx, cancel := context.WithCancel(a.ctx)
	s := &supervisor{
		a: a, c: c, ns: ns, id: runtimeID(c), exits: make(chan runtime.Exit, 4), remove: cancel, done: make(chan struct{}),
		st: &v1.ContainerStatus{Phase: v1.ContainerPhase_CONTAINER_PHASE_CREATING},
	}
	// Reported before the Manager stream starts, so its first snapshot
	// holds every adopted container.
	s.report()
	go s.run(ctx)
	return s
}

func (s *supervisor) hostNetwork() bool { return s.c.GetSpec().GetHostNetwork() }

// report publishes the current status on the state stream.
func (s *supervisor) report() {
	c := proto.Clone(s.c).(*v1.Container)
	c.Status = proto.Clone(s.st).(*v1.ContainerStatus)
	c.Status.Ipv4, c.Status.Ipv6 = s.c.GetStatus().GetIpv4(), s.c.GetStatus().GetIpv6()
	s.a.state.Put(containerKey(c), stream.Wrap(c))
}

func (s *supervisor) setPhase(p v1.ContainerPhase, msg string) {
	s.st.Phase, s.st.Message = p, msg
	if p != v1.ContainerPhase_CONTAINER_PHASE_RUNNING {
		s.st.Ready = false
	}
	s.report()
}

func (s *supervisor) run(ctx context.Context) {
	defer close(s.done)
	// The agent stopping ends supervisors too, but containers outlive it.
	defer func() {
		if s.a.ctx.Err() == nil {
			s.cleanup()
		}
	}()
	running, err := s.prepare(ctx)
	if err != nil {
		return // ctx ended
	}
	backoff := backoffMin
	for {
		if !running {
			task, err := s.a.rt.Restart(ctx, s.id)
			if err == nil {
				err = s.start(ctx, task)
			}
			if err != nil {
				if ctx.Err() != nil {
					return
				}
				s.setPhase(v1.ContainerPhase_CONTAINER_PHASE_BACKOFF, err.Error())
				if !sleep(ctx, backoff) {
					return
				}
				backoff = min(2*backoff, backoffMax)
				continue
			}
		}
		code, err := s.wait(ctx)
		if err != nil {
			return // ctx ended
		}
		running = false
		s.st.ExitCode, s.st.FinishTime = int32(code), timestamppb.Now()
		policy := s.c.GetSpec().GetRestartPolicy()
		if policy == v1.RestartPolicy_RESTART_POLICY_NO || (policy == v1.RestartPolicy_RESTART_POLICY_ON_FAILURE && code == 0) {
			phase := v1.ContainerPhase_CONTAINER_PHASE_SUCCEEDED
			if code != 0 {
				phase = v1.ContainerPhase_CONTAINER_PHASE_FAILED
			}
			s.setPhase(phase, fmt.Sprintf("exited with code %d", code))
			<-ctx.Done()
			return
		}
		if time.Since(s.started) > backoffReset {
			backoff = backoffMin
		}
		s.setPhase(v1.ContainerPhase_CONTAINER_PHASE_BACKOFF, fmt.Sprintf("exited with code %d, restarting in %s", code, backoff))
		if !sleep(ctx, backoff) {
			return
		}
		backoff = min(2*backoff, backoffMax)
		s.st.Restarts++
	}
}

// prepare sets up the network, files and image and creates the container,
// retrying until it works or ctx ends. A container that already runs
// (the agent restarted) is adopted; running reports that.
func (s *supervisor) prepare(ctx context.Context) (running bool, err error) {
	for {
		running, err = s.setup(ctx)
		if err == nil || ctx.Err() != nil {
			return running, ctx.Err()
		}
		s.setPhase(v1.ContainerPhase_CONTAINER_PHASE_CREATING, err.Error())
		if !sleep(ctx, retryEvery) {
			return false, ctx.Err()
		}
	}
}

func (s *supervisor) setup(ctx context.Context) (bool, error) {
	var netns string
	if !s.hostNetwork() {
		var err error
		if netns, err = s.a.net.attach(s.c, s.ns); err != nil {
			return false, fmt.Errorf("network: %w", err)
		}
	}
	// A container that runs since before an agent restart is adopted; any
	// other is created again, since its files may be gone (reboot).
	if info, ok := s.a.adopted(s.id); ok && info.Running {
		s.st.ImageDigest, s.cgroupID, s.started = info.ImageDigest, info.CgroupID, info.StartedAt
		if err := s.a.net.cgroup(0, s.cgroupID, s.domainNS()); err != nil {
			return false, err
		}
		s.st.StartTime = timestamppb.New(info.StartedAt)
		s.running()
		return true, nil
	}
	if err := s.a.rt.Delete(ctx, s.id); err != nil {
		return false, err
	}

	spec := runtime.Spec{
		ID: s.id, Image: s.c.GetSpec().GetImage(), Command: s.c.GetSpec().GetCommand(), Args: s.c.GetSpec().GetArgs(),
		WorkingDir: s.c.GetSpec().GetWorkingDir(), NetNS: netns, Runtime: s.ns.GetRuntimeClass(), Privileged: s.c.GetSpec().GetPrivileged(),
		Labels:   map[string]string{keyLabel: s.c.GetMeta().GetNamespace() + "/" + s.c.GetMeta().GetName()},
		LogPath:  logPath(s.a.cfg.LogDir, s.c.GetMeta().GetNamespace(), s.c.GetMeta().GetName()),
		Hostname: s.c.GetMeta().GetName(),
	}
	if r := s.c.GetSpec().GetResources(); r != nil {
		spec.CPURequestMillis, spec.CPULimitMillis, spec.MemoryLimitBytes, spec.PidsLimit = r.GetCpuRequestMillis(), r.GetCpuLimitMillis(), r.GetMemoryLimitBytes(), r.GetPidsLimit()
	}
	env, mounts, err := materialize(s.dir(), s.c, s.a.dataFor())
	if err != nil {
		return false, err
	}
	dns, err := s.dnsMounts()
	if err != nil {
		return false, err
	}
	spec.Env, spec.Mounts = env, append(dns, mounts...)
	s.setPhase(v1.ContainerPhase_CONTAINER_PHASE_CREATING, "pulling "+spec.Image)
	if s.st.ImageDigest, err = s.a.rt.Pull(ctx, spec.Image); err != nil {
		return false, fmt.Errorf("pull %s: %w", spec.Image, err)
	}
	task, err := s.a.rt.Create(ctx, spec)
	if err != nil {
		return false, err
	}
	return true, s.start(ctx, task)
}

// start maps the created task's cgroup, then starts it: connections the
// application opens at once must already see socket load balancing.
func (s *supervisor) start(ctx context.Context, t runtime.Task) error {
	if err := s.a.net.cgroup(s.cgroupID, t.CgroupID, s.domainNS()); err != nil {
		return err
	}
	s.cgroupID = t.CgroupID
	s.started = time.Now()
	if err := s.a.rt.Start(ctx, s.id); err != nil {
		return err
	}
	s.st.StartTime = timestamppb.New(s.started)
	s.running()
	return nil
}

func (s *supervisor) running() {
	// Without a readiness probe a running container is ready.
	s.st.Ready = s.c.GetSpec().GetReadinessProbe() == nil
	s.st.Phase, s.st.Message = v1.ContainerPhase_CONTAINER_PHASE_RUNNING, ""
	s.report()
}

// domainNS is the namespace whose domain the container's sockets use, or
// nil for host network containers (they use the host's).
func (s *supervisor) domainNS() *v1.Namespace {
	if s.hostNetwork() {
		return nil
	}
	return s.ns
}

// wait runs the probes until the task exits and returns its exit code. A
// failed startup or liveness probe stops the task, which then counts as
// an exit like any other.
func (s *supervisor) wait(ctx context.Context) (int, error) {
	pctx, stop := context.WithCancel(ctx)
	defer stop()
	results := make(chan probeEvent, 1)
	go s.probe(pctx, results)
	for {
		select {
		case <-ctx.Done():
			return 0, ctx.Err()
		case e := <-s.exits:
			if e.At.Before(s.started) {
				continue
			}
			return e.Code, nil
		case ev := <-results:
			if ev.ready != nil && *ev.ready != s.st.Ready {
				s.st.Ready = *ev.ready
				s.report()
			}
			if ev.kill != "" {
				s.a.event(s.c, "Warning", "Unhealthy", ev.kill)
				if err := s.a.rt.Stop(ctx, s.id, stopGrace); err != nil && ctx.Err() == nil {
					s.a.log.Warn("stop unhealthy container", "container", s.id, "err", err)
				}
			}
		}
	}
}

type probeEvent struct {
	ready *bool
	kill  string // why the task must stop
}

// probe runs the startup probe until it succeeds, then liveness and
// readiness, each on its own period.
func (s *supervisor) probe(ctx context.Context, out chan<- probeEvent) {
	spec := s.c.GetSpec()
	if spec.GetStartupProbe() == nil && spec.GetLivenessProbe() == nil && spec.GetReadinessProbe() == nil {
		return
	}
	pr := prober{exec: func(ctx context.Context, cmd []string) (int, error) { return s.a.rt.Exec(ctx, s.id, cmd) }}
	if s.hostNetwork() {
		pr.addr, pr.dial = netip.AddrFrom4([4]byte{127, 0, 0, 1}), (&net.Dialer{}).DialContext
	} else {
		pr.addr, _ = netip.ParseAddr(s.c.GetStatus().GetIpv4())
		pr.dial = s.a.net.dialer(s.ns)
	}
	send := func(ev probeEvent) bool {
		select {
		case out <- ev:
			return true
		case <-ctx.Done():
			return false
		}
	}
	if p := spec.GetStartupProbe(); p != nil {
		t := &probeTracker{probe: p}
		if !sleep(ctx, time.Duration(p.GetInitialDelaySeconds())*time.Second) {
			return
		}
		for t.result != probeOK {
			if t.observe(pr.check(ctx, p)) == probeFailed {
				send(probeEvent{kill: "startup probe failed"})
				return
			}
			if t.result != probeOK && !sleep(ctx, periodOf(p)) {
				return
			}
		}
	}
	live, ready := spec.GetLivenessProbe(), spec.GetReadinessProbe()
	run := func(p *v1.Probe, on func(probeResult) bool) {
		if p == nil {
			return
		}
		t := &probeTracker{probe: p}
		if !sleep(ctx, time.Duration(p.GetInitialDelaySeconds())*time.Second) {
			return
		}
		for {
			if !on(t.observe(pr.check(ctx, p))) || !sleep(ctx, periodOf(p)) {
				return
			}
		}
	}
	go run(live, func(r probeResult) bool {
		if r == probeFailed {
			send(probeEvent{kill: "liveness probe failed"})
			return false
		}
		return true
	})
	run(ready, func(r probeResult) bool {
		ok := r == probeOK
		return send(probeEvent{ready: &ok})
	})
}

// cleanup removes the container, its network and files once the
// supervisor is told to stop.
func (s *supervisor) cleanup() {
	ctx := context.WithoutCancel(s.a.ctx)
	if err := s.a.rt.Stop(ctx, s.id, stopGrace); err != nil {
		s.a.log.Warn("stop container", "container", s.id, "err", err)
	}
	err := errors.Join(
		s.a.rt.Delete(ctx, s.id),
		s.a.net.cgroup(s.cgroupID, 0, s.domainNS()),
		os.RemoveAll(s.dir()),
	)
	if !s.hostNetwork() {
		err = errors.Join(err, s.a.net.detach(s.id))
	}
	if err != nil {
		s.a.log.Warn("remove container", "container", s.id, "err", err)
	}
	s.a.state.Delete(containerKey(s.c))
}

// dir holds the container's Config and Secret files and its resolv.conf;
// it is on tmpfs.
func (s *supervisor) dir() string { return filepath.Join(s.a.cfg.RunDir, "containers", s.id) }

// dnsMounts gives the container its resolver: the node's for host network
// containers (the DNS server itself forwards to them), the Atellar DNS
// server for everyone else.
func (s *supervisor) dnsMounts() ([]runtime.Mount, error) {
	if s.hostNetwork() {
		var out []runtime.Mount
		for _, f := range []string{"/etc/resolv.conf", "/etc/hosts", "/run/systemd/resolve"} {
			if _, err := os.Stat(f); err == nil {
				out = append(out, runtime.Mount{Source: f, Target: f, ReadOnly: true})
			}
		}
		return out, nil
	}
	resolv := filepath.Join(s.dir(), "resolv.conf")
	conf := fmt.Sprintf("nameserver 169.254.1.53\nnameserver fd00:a7e1::53\nsearch %s\noptions ndots:2\n", s.a.cfg.DNSDomain)
	hosts := filepath.Join(s.dir(), "hosts")
	hostsConf := fmt.Sprintf("127.0.0.1 localhost\n::1 localhost\n%s %s\n", s.c.GetStatus().GetIpv4(), s.c.GetMeta().GetName())
	if err := os.MkdirAll(s.dir(), 0o700); err != nil {
		return nil, err
	}
	if err := os.WriteFile(resolv, []byte(conf), 0o644); err != nil {
		return nil, err
	}
	if err := os.WriteFile(hosts, []byte(hostsConf), 0o644); err != nil {
		return nil, err
	}
	return []runtime.Mount{{Source: resolv, Target: "/etc/resolv.conf", ReadOnly: true}, {Source: hosts, Target: "/etc/hosts", ReadOnly: true}}, nil
}

// sleep waits d unless ctx ends first; it reports whether ctx is still live.
func sleep(ctx context.Context, d time.Duration) bool {
	if d <= 0 {
		return ctx.Err() == nil
	}
	t := time.NewTimer(d)
	defer t.Stop()
	select {
	case <-ctx.Done():
		return false
	case <-t.C:
		return true
	}
}
