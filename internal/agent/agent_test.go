package agent

import (
	"context"
	"errors"
	"io"
	"log/slog"
	"maps"
	"net"
	"os"
	"path/filepath"
	"slices"
	"sync"
	"testing"
	"time"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/agent/runtime"
	"github.com/hasirciogluhq/atellar/internal/network/datapath"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

type fakeContainer struct {
	spec    runtime.Spec
	running bool
	code    int
}

// fakeRuntime is containerd in memory.
type fakeRuntime struct {
	mu      sync.Mutex
	ctrs    map[string]*fakeContainer
	created []string
	deleted []string
	exits   chan runtime.Exit
}

func newFakeRuntime() *fakeRuntime {
	return &fakeRuntime{ctrs: map[string]*fakeContainer{}, exits: make(chan runtime.Exit, 16)}
}

func (f *fakeRuntime) Pull(context.Context, string) (string, error) { return "sha256:1", nil }

func (f *fakeRuntime) Create(_ context.Context, s runtime.Spec) (runtime.Task, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.ctrs[s.ID] != nil {
		return runtime.Task{}, errors.New("exists")
	}
	f.ctrs[s.ID] = &fakeContainer{spec: s}
	f.created = append(f.created, s.ID)
	return runtime.Task{CgroupID: 1}, nil
}

func (f *fakeRuntime) Restart(_ context.Context, id string) (runtime.Task, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if c := f.ctrs[id]; c == nil || c.running {
		return runtime.Task{}, errors.New("not restartable")
	}
	return runtime.Task{CgroupID: 2}, nil
}

func (f *fakeRuntime) Start(_ context.Context, id string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.ctrs[id].running = true
	return nil
}

// exit ends a container's task like its process exiting.
func (f *fakeRuntime) exit(id string, code int) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if c := f.ctrs[id]; c != nil && c.running {
		c.running, c.code = false, code
		f.exits <- runtime.Exit{ID: id, Code: code, At: time.Now()}
	}
}

func (f *fakeRuntime) Stop(_ context.Context, id string, _ time.Duration) error {
	f.exit(id, 137)
	return nil
}

func (f *fakeRuntime) Delete(_ context.Context, id string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.ctrs[id] != nil {
		delete(f.ctrs, id)
		f.deleted = append(f.deleted, id)
	}
	return nil
}

func (f *fakeRuntime) List(context.Context) ([]runtime.Info, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	var out []runtime.Info
	for id, c := range f.ctrs {
		out = append(out, runtime.Info{ID: id, Labels: c.spec.Labels, Running: c.running, ExitCode: c.code})
	}
	return out, nil
}

func (f *fakeRuntime) Exits(context.Context) <-chan runtime.Exit { return f.exits }

func (f *fakeRuntime) Exec(context.Context, string, []string) (int, error) { return 0, nil }

func (f *fakeRuntime) state() (created, deleted []string, running map[string]bool) {
	f.mu.Lock()
	defer f.mu.Unlock()
	running = map[string]bool{}
	for id, c := range f.ctrs {
		running[id] = c.running
	}
	return slices.Clone(f.created), slices.Clone(f.deleted), running
}

// fakeNetwork records what the agent asks of the data plane.
type fakeNetwork struct {
	mu       sync.Mutex
	attached map[string]bool
	applied  netState
}

func (n *fakeNetwork) attach(c *v1.Container, _ *v1.Namespace) (string, error) {
	n.mu.Lock()
	defer n.mu.Unlock()
	n.attached[runtimeID(c)] = true
	return "/run/netns/" + runtimeID(c), nil
}

func (n *fakeNetwork) detach(id string) error {
	n.mu.Lock()
	defer n.mu.Unlock()
	delete(n.attached, id)
	return nil
}

func (n *fakeNetwork) cgroup(uint64, uint64, *v1.Namespace) error { return nil }
func (n *fakeNetwork) dialer(*v1.Namespace) func(context.Context, string, string) (net.Conn, error) {
	return nil
}

func (n *fakeNetwork) apply(s netState) error {
	n.mu.Lock()
	defer n.mu.Unlock()
	n.applied = s
	return nil
}

func (n *fakeNetwork) health() []*v1.PeerState                        { return nil }
func (n *fakeNetwork) container(int) (string, string)                 { return "", "" }
func (n *fakeNetwork) run(ctx context.Context, _ func(datapath.Flow)) { <-ctx.Done() }

func testAgent(t *testing.T, rt *fakeRuntime) (*Agent, *fakeNetwork) {
	t.Helper()
	ctx, cancel := context.WithCancel(context.Background())
	t.Cleanup(cancel)
	dir := t.TempDir()
	cfg := Config{LogDir: filepath.Join(dir, "log"), RunDir: filepath.Join(dir, "run"), StateDir: filepath.Join(dir, "state"), DNSDomain: "atellar.internal"}
	n := &fakeNetwork{attached: map[string]bool{}}
	a := newAgent(cfg, &Credentials{Node: "n1", Cluster: "eu"}, nil, rt, n, slog.New(slog.NewTextHandler(io.Discard, nil)))
	a.ctx = ctx
	return a, n
}

var web = &v1.Namespace{Meta: &v1.Meta{Name: "web"}, NamespaceId: 7, NetworkType: v1.NetworkType_NETWORK_TYPE_DEFAULT}

func container(name string, mod func(*v1.Container)) *v1.Container {
	c := &v1.Container{
		Meta:   &v1.Meta{Name: name, Namespace: "web"},
		Spec:   &v1.ContainerSpec{Image: "nginx"},
		Status: &v1.ContainerStatus{Node: "n1", Ipv4: "10.128.0.5", Ipv6: "fd00::5"},
	}
	if mod != nil {
		mod(c)
	}
	return c
}

// desire hands the agent a complete desired state, as a Manager sync does.
func desire(a *Agent, objs ...*v1.Container) {
	cs := &v1.Changes{Changes: []*v1.Change{{Key: stream.ObjectKey("namespaces", web), Put: stream.Wrap(web)}}}
	for _, o := range objs {
		cs.Changes = append(cs.Changes, &v1.Change{Key: containerKey(o), Put: stream.Wrap(o)})
	}
	cs.Changes = append(cs.Changes, &v1.Change{Synced: true})
	a.mu.Lock()
	a.desired.Reset()
	a.desired.Apply(cs)
	a.mu.Unlock()
}

func status(a *Agent, c *v1.Container) *v1.ContainerStatus {
	r, ok := a.state.Get(containerKey(c))
	if !ok {
		return nil
	}
	return stream.Unwrap(r).(*v1.Container).GetStatus()
}

func waitFor(t *testing.T, what string, cond func() bool) {
	t.Helper()
	for deadline := time.Now().Add(10 * time.Second); !cond(); time.Sleep(10 * time.Millisecond) {
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for %s", what)
		}
	}
}

func phaseIs(a *Agent, c *v1.Container, p v1.ContainerPhase) func() bool {
	return func() bool { return status(a, c).GetPhase() == p }
}

func TestLifecycle(t *testing.T) {
	rt := newFakeRuntime()
	a, n := testAgent(t, rt)
	go a.dispatchExits(a.ctx, rt.exits)

	// Nothing is touched before the first full sync.
	a.reconcile(false, true)
	if len(a.sups) != 0 || n.applied.namespaces != nil {
		t.Fatal("reconciled without desired state")
	}

	api := container("api", nil)
	desire(a, api)
	a.reconcile(false, true)
	waitFor(t, "api running", phaseIs(a, api, v1.ContainerPhase_CONTAINER_PHASE_RUNNING))
	if st := status(a, api); !st.GetReady() || st.GetImageDigest() != "sha256:1" || st.GetIpv4() != "10.128.0.5" {
		t.Fatalf("status = %v", st)
	}
	if n.applied.namespaces[7] == nil || !n.applied.veths[vethName("web_api")] {
		t.Fatalf("network state = %+v", n.applied)
	}
	if _, err := os.Stat(a.specPath("web_api")); err != nil {
		t.Fatalf("spec not saved: %v", err)
	}
	spec := rt.ctrs["web_api"].spec
	if spec.NetNS != "/run/netns/web_api" || len(spec.Mounts) != 2 || spec.Mounts[0].Target != "/etc/resolv.conf" {
		t.Fatalf("runtime spec = %+v", spec)
	}

	// A crash restarts it after the backoff.
	rt.exit("web_api", 1)
	waitFor(t, "api restarted", func() bool {
		st := status(a, api)
		return st.GetPhase() == v1.ContainerPhase_CONTAINER_PHASE_RUNNING && st.GetRestarts() == 1 && st.GetExitCode() == 1
	})

	// A new spec replaces the container; labels alone do not.
	relabeled := container("api", func(c *v1.Container) { c.Meta.Labels = map[string]string{"a": "b"} })
	desire(a, relabeled)
	a.reconcile(false, false)
	if created, _, _ := rt.state(); len(created) != 1 {
		t.Fatalf("relabel recreated the container: %v", created)
	}
	updated := container("api", func(c *v1.Container) { c.Spec.Image = "nginx:2" })
	desire(a, updated)
	a.reconcile(false, false)
	waitFor(t, "api recreated", func() bool {
		created, deleted, running := rt.state()
		return len(created) == 2 && len(deleted) == 1 && running["web_api"]
	})
	if rt.ctrs["web_api"].spec.Image != "nginx:2" {
		t.Fatal("old spec still runs")
	}

	// Fencing stops what the Manager reschedules, not what stays.
	stay := container("db", func(c *v1.Container) { c.FailurePolicy = v1.FailurePolicy_FAILURE_POLICY_STAY })
	desire(a, updated, stay)
	a.reconcile(true, false)
	waitFor(t, "fenced api removed", func() bool {
		_, _, running := rt.state()
		_, apiThere := running["web_api"]
		return !apiThere && running["web_db"]
	})

	// Removal deletes the container, its network, spec and state.
	desire(a)
	a.reconcile(false, true)
	waitFor(t, "all removed", func() bool {
		_, _, running := rt.state()
		return len(running) == 0 && status(a, stay) == nil
	})
	if len(n.attached) != 0 {
		t.Fatalf("still attached: %v", n.attached)
	}
	if _, err := os.Stat(a.specPath("web_db")); !os.IsNotExist(err) {
		t.Fatalf("spec kept: %v", err)
	}
}

func TestRestartPolicy(t *testing.T) {
	tests := []struct {
		policy  v1.RestartPolicy
		code    int
		want    v1.ContainerPhase
		restart bool
	}{
		{v1.RestartPolicy_RESTART_POLICY_NO, 0, v1.ContainerPhase_CONTAINER_PHASE_SUCCEEDED, false},
		{v1.RestartPolicy_RESTART_POLICY_NO, 3, v1.ContainerPhase_CONTAINER_PHASE_FAILED, false},
		{v1.RestartPolicy_RESTART_POLICY_ON_FAILURE, 0, v1.ContainerPhase_CONTAINER_PHASE_SUCCEEDED, false},
		{v1.RestartPolicy_RESTART_POLICY_ON_FAILURE, 1, v1.ContainerPhase_CONTAINER_PHASE_BACKOFF, true},
		{v1.RestartPolicy_RESTART_POLICY_UNSPECIFIED, 0, v1.ContainerPhase_CONTAINER_PHASE_BACKOFF, true},
	}
	for _, tt := range tests {
		t.Run(tt.policy.String()+"/"+string(rune('0'+tt.code)), func(t *testing.T) {
			rt := newFakeRuntime()
			a, _ := testAgent(t, rt)
			go a.dispatchExits(a.ctx, rt.exits)
			c := container("job", func(c *v1.Container) { c.Spec.RestartPolicy = tt.policy })
			desire(a, c)
			a.reconcile(false, false)
			waitFor(t, "running", phaseIs(a, c, v1.ContainerPhase_CONTAINER_PHASE_RUNNING))
			rt.exit("web_job", tt.code)
			waitFor(t, tt.want.String(), phaseIs(a, c, tt.want))
			if tt.restart {
				waitFor(t, "restarted", func() bool { return status(a, c).GetRestarts() == 1 })
			} else if _, _, running := rt.state(); running["web_job"] {
				t.Fatal("restarted")
			}
		})
	}
}

// TestRestore restarts the agent next to running containers: the one with
// a saved spec is adopted, not recreated; the unknown one is removed once
// the Manager's state arrives.
func TestRestore(t *testing.T) {
	rt := newFakeRuntime()
	a, _ := testAgent(t, rt)
	api := container("api", nil)
	if err := a.saveSpec(api, web); err != nil {
		t.Fatal(err)
	}
	rt.ctrs["web_api"] = &fakeContainer{spec: runtime.Spec{ID: "web_api", Labels: map[string]string{keyLabel: "web/api"}}, running: true}
	rt.ctrs["web_old"] = &fakeContainer{spec: runtime.Spec{ID: "web_old", Labels: map[string]string{keyLabel: "web/old"}}, running: true}

	if err := a.restore(a.ctx); err != nil {
		t.Fatal(err)
	}
	waitFor(t, "api adopted", phaseIs(a, api, v1.ContainerPhase_CONTAINER_PHASE_RUNNING))
	desire(a, api)
	a.reconcile(false, false)
	waitFor(t, "orphan removed", func() bool {
		_, _, running := rt.state()
		_, old := running["web_old"]
		return !old && running["web_api"]
	})
	if created, _, _ := rt.state(); len(created) != 0 {
		t.Fatalf("created %v, want adoption", created)
	}
	if got := slices.Sorted(maps.Keys(a.sups)); len(got) != 1 {
		t.Fatalf("supervisors = %v", got)
	}
}
