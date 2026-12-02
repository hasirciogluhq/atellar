// Package host performs the machine level steps of the install commands:
// files under /etc and the service of a role, as a systemd unit or an
// OpenRC script depending on the init system. Paths and the command runner
// are fields so tests can redirect them.
package host

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
)

const (
	// Binary is the single atellar executable every service runs.
	Binary = "/usr/local/bin/atellar"
	LogDir = "/var/log/atellar"
)

// Host is the machine the install commands change.
type Host struct {
	// Root prefixes every path; empty means "/".
	Root string
	// Run runs a command; nil runs the real binary.
	Run func(name string, args ...string) error
}

// Service is one long-running atellar role.
type Service struct {
	// Name of the unit or init script, e.g. atellar-agent.
	Name        string
	Description string
	// Args after the binary, e.g. ["agent", "run"].
	Args []string
	// EnvFile holds KEY=value lines read before start; optional.
	EnvFile string
	// After lists services that must run first (containerd, postgresql).
	After []string
}

// Path maps an absolute path into Root.
func (h Host) Path(p string) string { return filepath.Join(h.Root, p) }

func (h Host) run(name string, args ...string) error {
	if h.Run != nil {
		return h.Run(name, args...)
	}
	out, err := exec.Command(name, args...).CombinedOutput()
	if err != nil {
		return fmt.Errorf("%s %s: %s: %w", name, strings.Join(args, " "), strings.TrimSpace(string(out)), err)
	}
	return nil
}

// WriteFile creates parent directories and writes data with mode.
func (h Host) WriteFile(path string, data []byte, mode os.FileMode) error {
	full := h.Path(path)
	if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
		return err
	}
	if err := os.WriteFile(full, data, mode); err != nil {
		return err
	}
	return os.Chmod(full, mode)
}

// systemd reports whether the machine boots with systemd; otherwise OpenRC
// is assumed (Alpine, Gentoo).
func (h Host) systemd() bool {
	_, err := os.Stat(h.Path("/run/systemd/system"))
	return err == nil
}

// Install writes the service, enables it at boot and (re)starts it.
func (h Host) Install(s Service) error {
	if h.systemd() {
		if err := h.WriteFile("/etc/systemd/system/"+s.Name+".service", []byte(s.unit()), 0o644); err != nil {
			return err
		}
		if err := h.run("systemctl", "daemon-reload"); err != nil {
			return err
		}
		if err := h.run("systemctl", "enable", s.Name); err != nil {
			return err
		}
		return h.run("systemctl", "restart", s.Name)
	}
	if err := h.WriteFile("/etc/init.d/"+s.Name, []byte(s.openrc()), 0o755); err != nil {
		return err
	}
	if err := h.run("rc-update", "add", s.Name, "default"); err != nil {
		return err
	}
	return h.run("rc-service", s.Name, "restart")
}

// unit is the systemd form of s.
func (s Service) unit() string {
	var b strings.Builder
	after := strings.Join(append([]string{"network-online.target"}, suffix(s.After, ".service")...), " ")
	fmt.Fprintf(&b, "[Unit]\nDescription=%s\nAfter=%s\nWants=network-online.target\n", s.Description, after)
	for _, a := range s.After {
		fmt.Fprintf(&b, "Requires=%s.service\n", a)
	}
	b.WriteString("\n[Service]\nType=simple\n")
	if s.EnvFile != "" {
		fmt.Fprintf(&b, "EnvironmentFile=%s\n", s.EnvFile)
	}
	fmt.Fprintf(&b, "ExecStart=%s %s\nRestart=always\nRestartSec=5\n\n[Install]\nWantedBy=multi-user.target\n", Binary, strings.Join(s.Args, " "))
	return b.String()
}

// openrc is the OpenRC form of s, supervised so it restarts like systemd's
// Restart=always.
func (s Service) openrc() string {
	var b strings.Builder
	b.WriteString("#!/sbin/openrc-run\n")
	fmt.Fprintf(&b, "description=%q\n", s.Description)
	b.WriteString("supervisor=supervise-daemon\nrespawn_delay=5\nrespawn_max=0\n")
	fmt.Fprintf(&b, "command=%q\ncommand_args=%q\n", Binary, strings.Join(s.Args, " "))
	fmt.Fprintf(&b, "output_log=%q\nerror_log=%q\n", LogDir+"/"+s.Name+".log", LogDir+"/"+s.Name+".log")
	if s.EnvFile != "" {
		fmt.Fprintf(&b, "\nstart_pre() {\n\tset -a\n\t. %s\n\tset +a\n\tmkdir -p %s\n}\n", s.EnvFile, LogDir)
	} else {
		fmt.Fprintf(&b, "\nstart_pre() {\n\tmkdir -p %s\n}\n", LogDir)
	}
	fmt.Fprintf(&b, "\ndepend() {\n\tneed net %s\n}\n", strings.Join(s.After, " "))
	return b.String()
}

func suffix(list []string, s string) []string {
	out := make([]string, len(list))
	for i, v := range list {
		out[i] = v + s
	}
	return out
}
