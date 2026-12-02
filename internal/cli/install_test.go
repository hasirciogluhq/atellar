package cli

import (
	"bytes"
	"os"
	"os/exec"
	"reflect"
	"strings"
	"testing"

	"github.com/hasirciogluhq/atellar/internal/host"
)

func TestInstall(t *testing.T) {
	tests := []struct {
		name    string
		args    []string
		env     map[string]string
		systemd bool
		creds   string // credentials file created before install
		envFile string
		calls   [][]string
		service string   // path of the unit or init script
		want    []string // lines of the service file
		err     string
	}{
		{
			name: "hub, systemd, local database",
			args: []string{"hub", "install", "--database-url", "postgres://a:b@localhost/atellar?sslmode=disable&x=1", "--admin-token", `t"$k`, "--secret-key", "AAAA"},
			env:  map[string]string{"ATELLAR_SAN": "hub.example.com"}, systemd: true,
			envFile: "ATELLAR_ADMIN_TOKEN=\"t\\\"\\$k\"\nATELLAR_DATABASE_URL=\"postgres://a:b@localhost/atellar?sslmode=disable&x=1\"\nATELLAR_SAN=\"hub.example.com\"\nATELLAR_SECRET_KEY=\"AAAA\"\n",
			calls:   [][]string{{"systemctl", "daemon-reload"}, {"systemctl", "enable", "atellar-hub"}, {"systemctl", "restart", "atellar-hub"}},
			service: "/etc/systemd/system/atellar-hub.service",
			want:    []string{"ExecStart=/usr/local/bin/atellar hub run", "EnvironmentFile=/etc/atellar/hub.env", "Requires=postgresql.service"},
		},
		{
			name:    "hub, openrc, remote database",
			args:    []string{"hub", "install", "--database-url", "host=db.internal dbname=atellar", "--backbone-pool", "100.80.0.0/12"},
			envFile: "ATELLAR_BACKBONE_POOL=\"100.80.0.0/12\"\nATELLAR_DATABASE_URL=\"host=db.internal dbname=atellar\"\n",
			calls:   [][]string{{"rc-update", "add", "atellar-hub", "default"}, {"rc-service", "atellar-hub", "restart"}},
			service: "/etc/init.d/atellar-hub",
			want:    []string{`command_args="hub run"`, ". /etc/atellar/hub.env", "\tneed net \n"},
		},
		{name: "hub without database", args: []string{"hub", "install"}, err: "--database-url is required"},
		{name: "hub with a bad pool", args: []string{"hub", "install", "--database-url", "postgres:///a", "--default-pool-v4", "x"}, err: "address pool"},
		{
			name:  "manager, unix socket database",
			args:  []string{"manager", "install", "--advertise", "10.0.0.1:7441", "--database-url", "postgres:///atellar?host=/run/postgresql"},
			creds: "/etc/atellar/manager.json", systemd: true,
			envFile: "ATELLAR_ADVERTISE=\"10.0.0.1:7441\"\nATELLAR_DATABASE_URL=\"postgres:///atellar?host=/run/postgresql\"\n",
			calls:   [][]string{{"systemctl", "daemon-reload"}, {"systemctl", "enable", "atellar-manager"}, {"systemctl", "restart", "atellar-manager"}},
			service: "/etc/systemd/system/atellar-manager.service",
			want:    []string{"ExecStart=/usr/local/bin/atellar manager run", "After=network-online.target postgresql.service"},
		},
		{
			name:  "manager, memory store",
			args:  []string{"manager", "install", "--advertise", "10.0.0.1:7441"},
			creds: "/etc/atellar/manager.json", systemd: true,
			envFile: "ATELLAR_ADVERTISE=\"10.0.0.1:7441\"\n",
			calls:   [][]string{{"systemctl", "daemon-reload"}, {"systemctl", "enable", "atellar-manager"}, {"systemctl", "restart", "atellar-manager"}},
			service: "/etc/systemd/system/atellar-manager.service",
			want:    []string{"After=network-online.target\n"},
		},
		{name: "manager before join", args: []string{"manager", "install", "--advertise", "10.0.0.1:7441"}, err: `run "atellar manager join" first`},
		{name: "manager without advertise", args: []string{"manager", "install"}, creds: "/etc/atellar/manager.json", err: "--advertise is required"},
		{
			name:    "agent, openrc",
			args:    []string{"agent", "install", "--credentials", "/etc/atellar/node.json"},
			creds:   "/etc/atellar/node.json",
			envFile: "ATELLAR_CREDENTIALS=\"/etc/atellar/node.json\"\n",
			calls:   [][]string{{"rc-update", "add", "atellar-agent", "default"}, {"rc-service", "atellar-agent", "restart"}},
			service: "/etc/init.d/atellar-agent",
			want:    []string{`command_args="agent run"`, ". /etc/atellar/agent.env", "need net containerd"},
		},
		{name: "agent before join", args: []string{"agent", "install"}, err: `run "atellar agent join" first`},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			for k, v := range tt.env {
				t.Setenv(k, v)
			}
			var calls [][]string
			h := host.Host{Root: t.TempDir(), Run: func(name string, args ...string) error {
				calls = append(calls, append([]string{name}, args...))
				return nil
			}}
			if tt.systemd {
				if err := os.MkdirAll(h.Path("/run/systemd/system"), 0o755); err != nil {
					t.Fatal(err)
				}
			}
			if tt.creds != "" {
				if err := h.WriteFile(tt.creds, []byte("{}"), 0o600); err != nil {
					t.Fatal(err)
				}
			}
			var out bytes.Buffer
			root := NewRoot(&out, h)
			root.SetArgs(tt.args)
			err := root.Execute()
			if tt.err != "" {
				if err == nil || !strings.Contains(err.Error(), tt.err) {
					t.Fatalf("err = %v, want %q", err, tt.err)
				}
				if calls != nil {
					t.Fatalf("calls = %v after a failed check", calls)
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			envPath := h.Path("/etc/atellar/" + tt.args[0] + ".env")
			b, err := os.ReadFile(envPath)
			if err != nil {
				t.Fatal(err)
			}
			if string(b) != tt.envFile {
				t.Errorf("env file:\n%s\nwant:\n%s", b, tt.envFile)
			}
			if info, err := os.Stat(envPath); err != nil || info.Mode().Perm() != 0o600 {
				t.Errorf("env file mode = %v, %v", info.Mode(), err)
			}
			if !reflect.DeepEqual(calls, tt.calls) {
				t.Errorf("calls = %v, want %v", calls, tt.calls)
			}
			svc, err := os.ReadFile(h.Path(tt.service))
			if err != nil {
				t.Fatal(err)
			}
			for _, w := range tt.want {
				if !strings.Contains(string(svc), w) {
					t.Errorf("%s lacks %q:\n%s", tt.service, w, svc)
				}
			}
			if !strings.Contains(out.String(), "installed and started\nnext: ") {
				t.Errorf("output = %q", out.String())
			}
		})
	}
}

// TestEnvFileRoundTrip checks that a shell sourcing the env file, as the
// OpenRC script does, gets the values back unchanged.
func TestEnvFileRoundTrip(t *testing.T) {
	values := []string{`plain`, `a b`, `q"uote`, `d$ollar`, "back`tick", `back\slash`, `it's`, `postgres://u:p@h/db?a=1&b=2`}
	for _, v := range values {
		t.Run(v, func(t *testing.T) {
			h := host.Host{Root: t.TempDir(), Run: func(string, ...string) error { return nil }}
			if err := h.WriteFile("/etc/atellar/agent.json", []byte("{}"), 0o600); err != nil {
				t.Fatal(err)
			}
			root := NewRoot(&bytes.Buffer{}, h)
			root.SetArgs([]string{"agent", "install", "--dns-domain", v})
			if err := root.Execute(); err != nil {
				t.Fatal(err)
			}
			out, err := exec.Command("sh", "-c", `. "$1" && printf %s "$ATELLAR_DNS_DOMAIN"`, "sh", h.Path("/etc/atellar/agent.env")).Output()
			if err != nil {
				t.Fatal(err)
			}
			if string(out) != v {
				t.Errorf("sourced %q, want %q", out, v)
			}
		})
	}
}
