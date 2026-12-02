package runtime

import (
	"context"

	"github.com/containerd/containerd/containers"
	"github.com/containerd/containerd/contrib/seccomp"
	"github.com/containerd/containerd/oci"
	"github.com/containerd/containerd/plugin"
	specs "github.com/opencontainers/runtime-spec/specs-go"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

// Spec is one container to run.
type Spec struct {
	// ID is the containerd container ID, unique on the node.
	ID    string
	Image string
	// Command replaces the image entrypoint, Args the image cmd.
	Command    []string
	Args       []string
	WorkingDir string
	// Env holds KEY=value pairs that override the image env.
	Env    []string
	Mounts []Mount
	// NetNS is the network namespace path to join; empty means the host network.
	NetNS   string
	Runtime v1.RuntimeClass
	// Privileged gives all capabilities and devices, no seccomp and a writable /sys.
	Privileged       bool
	CPURequestMillis int64
	CPULimitMillis   int64
	MemoryLimitBytes int64
	PidsLimit        int64
	// Labels are stored on the containerd container and returned by List.
	Labels map[string]string
	// LogPath receives stdout and stderr as JSON lines.
	LogPath  string
	Hostname string
}

// Mount is a bind mount.
type Mount struct {
	Source   string
	Target   string
	ReadOnly bool
}

const cfsPeriod = 100000 // microseconds

func runtimeName(rc v1.RuntimeClass) string {
	if rc == v1.RuntimeClass_RUNTIME_CLASS_GVISOR {
		return "io.containerd.runsc.v1"
	}
	return plugin.RuntimeRuncV2
}

// specOpts builds the OCI spec on top of containerd's default spec and the image config.
func specOpts(s Spec) []oci.SpecOpts {
	opts := []oci.SpecOpts{
		oci.WithEnv(s.Env),
		oci.WithLinuxNamespace(specs.LinuxNamespace{Type: specs.CgroupNamespace}),
		// containerd's default spec sets a hard RLIMIT_NOFILE of 1024, too low for servers;
		// inherit the shim's limits instead, like CRI does.
		func(_ context.Context, _ oci.Client, _ *containers.Container, sp *specs.Spec) error {
			sp.Process.Rlimits = nil
			return nil
		},
	}
	if len(s.Command) > 0 {
		opts = append(opts, oci.WithProcessArgs(append(append([]string(nil), s.Command...), s.Args...)...))
	}
	if s.WorkingDir != "" {
		opts = append(opts, oci.WithProcessCwd(s.WorkingDir))
	}
	if s.Hostname != "" {
		opts = append(opts, oci.WithHostname(s.Hostname))
	}
	if s.NetNS == "" {
		opts = append(opts, oci.WithHostNamespace(specs.NetworkNamespace))
	} else {
		opts = append(opts, oci.WithLinuxNamespace(specs.LinuxNamespace{Type: specs.NetworkNamespace, Path: s.NetNS}))
	}
	mounts := make([]specs.Mount, 0, len(s.Mounts))
	for _, m := range s.Mounts {
		mode := "rw"
		if m.ReadOnly {
			mode = "ro"
		}
		mounts = append(mounts, specs.Mount{Destination: m.Target, Type: "bind", Source: m.Source, Options: []string{"rbind", mode}})
	}
	opts = append(opts, oci.WithMounts(mounts))
	if s.CPURequestMillis > 0 {
		opts = append(opts, oci.WithCPUShares(uint64(max(s.CPURequestMillis*1024/1000, 2))))
	}
	if s.CPULimitMillis > 0 {
		// The kernel rejects quotas below 1ms.
		opts = append(opts, oci.WithCPUCFS(max(s.CPULimitMillis*cfsPeriod/1000, 1000), cfsPeriod))
	}
	if s.MemoryLimitBytes > 0 {
		// Swap equal to the limit means no swap: the limit is a hard memory cap.
		opts = append(opts, oci.WithMemoryLimit(uint64(s.MemoryLimitBytes)), oci.WithMemorySwap(s.MemoryLimitBytes))
	}
	if s.PidsLimit > 0 {
		opts = append(opts, oci.WithPidsLimit(s.PidsLimit))
	}
	if s.Privileged {
		return append(opts, oci.WithPrivileged, oci.WithHostDevices, oci.WithAllDevicesAllowed)
	}
	// The seccomp profile depends on the capabilities, so it comes last.
	return append(opts, oci.WithDroppedCapabilities([]string{"CAP_NET_RAW"}), seccomp.WithDefaultProfile())
}
