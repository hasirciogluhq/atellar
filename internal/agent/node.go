package agent

import (
	"net"
	"os"
	"os/exec"
	"runtime"
	"slices"
	"strconv"
	"strings"

	"golang.org/x/sys/unix"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/version"
)

// gvisorShim is the containerd shim binary that provides the gVisor runtime class.
const gvisorShim = "containerd-shim-runsc-v1"

// hostFacts describes the machine.
func hostFacts() *v1.NodeStatus {
	st := &v1.NodeStatus{
		Os: osName(), Arch: runtime.GOARCH, AgentVersion: version.Version,
		Capacity:       &v1.NodeResources{CpuMillis: int64(runtime.NumCPU()) * 1000, MemoryBytes: memTotal()},
		RuntimeClasses: []v1.RuntimeClass{v1.RuntimeClass_RUNTIME_CLASS_RUNC},
	}
	var u unix.Utsname
	if unix.Uname(&u) == nil {
		st.Kernel = unix.ByteSliceToString(u.Release[:])
	}
	if _, err := exec.LookPath(gvisorShim); err == nil {
		st.RuntimeClasses = append(st.RuntimeClasses, v1.RuntimeClass_RUNTIME_CLASS_GVISOR)
	}
	return st
}

func osName() string {
	b, err := os.ReadFile("/etc/os-release")
	if err != nil {
		return runtime.GOOS
	}
	for line := range strings.Lines(string(b)) {
		if v, ok := strings.CutPrefix(strings.TrimSpace(line), "PRETTY_NAME="); ok {
			return strings.Trim(v, `"`)
		}
	}
	return runtime.GOOS
}

// memTotal reads MemTotal from /proc/meminfo, in bytes.
func memTotal() int64 {
	b, err := os.ReadFile("/proc/meminfo")
	if err != nil {
		return 0
	}
	for line := range strings.Lines(string(b)) {
		if f := strings.Fields(line); len(f) >= 2 && f[0] == "MemTotal:" {
			kb, _ := strconv.ParseInt(f[1], 10, 64)
			return kb << 10
		}
	}
	return 0
}

// localBridges are name prefixes of host-local virtual interfaces (Docker,
// libvirt, veth peers); their addresses repeat on every host and are never
// an underlay.
var localBridges = []string{"atl", "docker", "br-", "veth", "virbr"}

// hostAddresses lists the node's own interface addresses with prefix,
// the candidates for underlay segments.
func hostAddresses() []string {
	ifaces, err := net.Interfaces()
	if err != nil {
		return nil
	}
	var out []string
	for _, i := range ifaces {
		if i.Flags&net.FlagUp == 0 || i.Flags&net.FlagLoopback != 0 || slices.ContainsFunc(localBridges, func(p string) bool { return strings.HasPrefix(i.Name, p) }) {
			continue
		}
		addrs, _ := i.Addrs()
		for _, a := range addrs {
			if n, ok := a.(*net.IPNet); ok && n.IP.IsGlobalUnicast() {
				out = append(out, n.String())
			}
		}
	}
	return out
}
