package runtime

import (
	"context"
	"slices"
	"testing"

	"github.com/containerd/containerd/containers"
	"github.com/containerd/containerd/namespaces"
	"github.com/containerd/containerd/oci"
	specs "github.com/opencontainers/runtime-spec/specs-go"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

func TestRuntimeName(t *testing.T) {
	for rc, want := range map[v1.RuntimeClass]string{
		v1.RuntimeClass_RUNTIME_CLASS_UNSPECIFIED: "io.containerd.runc.v2",
		v1.RuntimeClass_RUNTIME_CLASS_RUNC:        "io.containerd.runc.v2",
		v1.RuntimeClass_RUNTIME_CLASS_GVISOR:      "io.containerd.runsc.v1",
	} {
		if got := runtimeName(rc); got != want {
			t.Errorf("runtimeName(%v) = %q, want %q", rc, got, want)
		}
	}
}

func netns(sp *specs.Spec) (specs.LinuxNamespace, bool) {
	for _, ns := range sp.Linux.Namespaces {
		if ns.Type == specs.NetworkNamespace {
			return ns, true
		}
	}
	return specs.LinuxNamespace{}, false
}

func TestSpecOpts(t *testing.T) {
	tests := []struct {
		name  string
		spec  Spec
		check func(*testing.T, *specs.Spec)
	}{
		{
			name: "defaults",
			spec: Spec{},
			check: func(t *testing.T, sp *specs.Spec) {
				if _, ok := netns(sp); ok {
					t.Error("host network spec has a network namespace")
				}
				if !slices.ContainsFunc(sp.Linux.Namespaces, func(ns specs.LinuxNamespace) bool { return ns.Type == specs.CgroupNamespace }) {
					t.Error("no cgroup namespace")
				}
				caps := sp.Process.Capabilities
				for _, set := range [][]string{caps.Bounding, caps.Effective, caps.Permitted} {
					if slices.Contains(set, "CAP_NET_RAW") {
						t.Error("CAP_NET_RAW not dropped")
					}
					if !slices.Contains(set, "CAP_NET_BIND_SERVICE") {
						t.Error("default capabilities missing")
					}
				}
				if !sp.Process.NoNewPrivileges {
					t.Error("no-new-privileges not set")
				}
				if sp.Linux.Seccomp == nil {
					t.Error("no seccomp profile")
				}
				if len(sp.Linux.MaskedPaths) == 0 || len(sp.Linux.ReadonlyPaths) == 0 {
					t.Error("masked or readonly paths missing")
				}
				if sp.Process.Rlimits != nil {
					t.Errorf("rlimits = %v, want inherited", sp.Process.Rlimits)
				}
				if r := sp.Linux.Resources; r.CPU != nil || r.Memory != nil || r.Pids != nil {
					t.Errorf("unexpected resources %+v", r)
				}
			},
		},
		{
			name: "process",
			spec: Spec{Command: []string{"/bin/sh", "-c"}, Args: []string{"echo hi"}, WorkingDir: "/srv", Hostname: "web", Env: []string{"A=1"}},
			check: func(t *testing.T, sp *specs.Spec) {
				if want := []string{"/bin/sh", "-c", "echo hi"}; !slices.Equal(sp.Process.Args, want) {
					t.Errorf("args = %q, want %q", sp.Process.Args, want)
				}
				if sp.Process.Cwd != "/srv" || sp.Hostname != "web" {
					t.Errorf("cwd %q hostname %q", sp.Process.Cwd, sp.Hostname)
				}
				if !slices.Contains(sp.Process.Env, "A=1") {
					t.Errorf("env %q lacks A=1", sp.Process.Env)
				}
			},
		},
		{
			name: "netns",
			spec: Spec{NetNS: "/run/netns/c1"},
			check: func(t *testing.T, sp *specs.Spec) {
				if ns, ok := netns(sp); !ok || ns.Path != "/run/netns/c1" {
					t.Errorf("network namespace = %+v", ns)
				}
			},
		},
		{
			name: "mounts",
			spec: Spec{Mounts: []Mount{{Source: "/a", Target: "/etc/a", ReadOnly: true}, {Source: "/b", Target: "/b"}}},
			check: func(t *testing.T, sp *specs.Spec) {
				want := map[string][]string{"/etc/a": {"rbind", "ro"}, "/b": {"rbind", "rw"}}
				for _, m := range sp.Mounts {
					if opts, ok := want[m.Destination]; ok {
						if m.Type != "bind" || !slices.Equal(m.Options, opts) {
							t.Errorf("mount %+v", m)
						}
						delete(want, m.Destination)
					}
				}
				if len(want) > 0 {
					t.Errorf("missing mounts %v", want)
				}
			},
		},
		{
			name: "limits",
			spec: Spec{CPURequestMillis: 500, CPULimitMillis: 1500, MemoryLimitBytes: 64 << 20, PidsLimit: 100},
			check: func(t *testing.T, sp *specs.Spec) {
				r := sp.Linux.Resources
				if *r.CPU.Shares != 512 || *r.CPU.Quota != 150000 || *r.CPU.Period != 100000 {
					t.Errorf("cpu %d %d %d", *r.CPU.Shares, *r.CPU.Quota, *r.CPU.Period)
				}
				if *r.Memory.Limit != 64<<20 || *r.Memory.Swap != 64<<20 {
					t.Errorf("memory %d swap %d", *r.Memory.Limit, *r.Memory.Swap)
				}
				if r.Pids.Limit != 100 {
					t.Errorf("pids %d", r.Pids.Limit)
				}
			},
		},
		{
			name: "tiny cpu",
			spec: Spec{CPURequestMillis: 1, CPULimitMillis: 1},
			check: func(t *testing.T, sp *specs.Spec) {
				if r := sp.Linux.Resources; *r.CPU.Shares != 2 || *r.CPU.Quota != 1000 {
					t.Errorf("shares %d quota %d", *r.CPU.Shares, *r.CPU.Quota)
				}
			},
		},
		{
			name: "privileged",
			spec: Spec{Privileged: true},
			check: func(t *testing.T, sp *specs.Spec) {
				if sp.Linux.Seccomp != nil || sp.Linux.MaskedPaths != nil || sp.Linux.ReadonlyPaths != nil {
					t.Error("privileged spec keeps seccomp or path restrictions")
				}
				if d := sp.Linux.Resources.Devices; len(d) == 0 || !d[len(d)-1].Allow || d[len(d)-1].Access != "rwm" {
					t.Errorf("devices %+v, want all allowed", d)
				}
			},
		},
	}
	ctx := namespaces.WithNamespace(context.Background(), namespace)
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			sp, err := oci.GenerateSpecWithPlatform(ctx, nil, "linux", &containers.Container{ID: "c1"}, specOpts(tt.spec)...)
			if err != nil {
				t.Fatal(err)
			}
			tt.check(t, sp)
		})
	}
}
