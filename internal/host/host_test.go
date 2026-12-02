package host

import (
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

type recorder struct {
	calls [][]string
	fail  string
}

func (r *recorder) run(name string, args ...string) error {
	r.calls = append(r.calls, append([]string{name}, args...))
	if r.fail != "" && name == r.fail {
		return errors.New(r.fail + " failed")
	}
	return nil
}

func TestWriteFile(t *testing.T) {
	h := Host{Root: t.TempDir()}
	if err := h.WriteFile("/etc/atellar/x.env", []byte("A=1\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	info, err := os.Stat(filepath.Join(h.Root, "etc/atellar/x.env"))
	if err != nil || info.Mode().Perm() != 0o600 {
		t.Fatalf("stat = %v, %v", info, err)
	}
}

var agent = Service{
	Name: "atellar-agent", Description: "Atellar node agent", Args: []string{"agent", "run"},
	EnvFile: "/etc/atellar/agent.env", After: []string{"containerd"},
}

func TestInstall(t *testing.T) {
	tests := []struct {
		name    string
		systemd bool
		file    string
		calls   [][]string
		content []string
	}{
		{
			name: "systemd", systemd: true, file: "/etc/systemd/system/atellar-agent.service",
			calls: [][]string{{"systemctl", "daemon-reload"}, {"systemctl", "enable", "atellar-agent"}, {"systemctl", "restart", "atellar-agent"}},
			content: []string{
				"ExecStart=/usr/local/bin/atellar agent run", "EnvironmentFile=/etc/atellar/agent.env",
				"After=network-online.target containerd.service", "Requires=containerd.service", "Restart=always",
			},
		},
		{
			name: "openrc", file: "/etc/init.d/atellar-agent",
			calls: [][]string{{"rc-update", "add", "atellar-agent", "default"}, {"rc-service", "atellar-agent", "restart"}},
			content: []string{
				"#!/sbin/openrc-run", `command="/usr/local/bin/atellar"`, `command_args="agent run"`,
				"supervisor=supervise-daemon", ". /etc/atellar/agent.env", "need net containerd",
			},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			rec := &recorder{}
			h := Host{Root: t.TempDir(), Run: rec.run}
			if tt.systemd {
				if err := os.MkdirAll(h.Path("/run/systemd/system"), 0o755); err != nil {
					t.Fatal(err)
				}
			}
			if err := h.Install(agent); err != nil {
				t.Fatal(err)
			}
			if !reflect.DeepEqual(rec.calls, tt.calls) {
				t.Fatalf("calls = %v, want %v", rec.calls, tt.calls)
			}
			b, err := os.ReadFile(h.Path(tt.file))
			if err != nil {
				t.Fatal(err)
			}
			for _, want := range tt.content {
				if !strings.Contains(string(b), want) {
					t.Errorf("%s lacks %q:\n%s", tt.file, want, b)
				}
			}
		})
	}
}

func TestInstallStopsOnError(t *testing.T) {
	rec := &recorder{fail: "rc-update"}
	h := Host{Root: t.TempDir(), Run: rec.run}
	if err := h.Install(agent); err == nil || len(rec.calls) != 1 {
		t.Fatalf("err = %v, calls = %v", err, rec.calls)
	}
}
