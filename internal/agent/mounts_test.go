package agent

import (
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

func TestMaterialize(t *testing.T) {
	d := data{
		configs: map[string]*v1.Config{"web/app": {Data: map[string]string{"mode": "prod", "level": "info"}}},
		secrets: map[string]*v1.Secret{"web/db": {Data: map[string][]byte{"password": []byte("s3cret")}}},
	}
	ref := func(name, key string) *v1.KeyRef { return &v1.KeyRef{Name: name, Key: key} }
	ctr := func(ns string, env []*v1.EnvVar, mounts []*v1.Mount) *v1.Container {
		return &v1.Container{Meta: &v1.Meta{Namespace: ns, Name: "api"}, Spec: &v1.ContainerSpec{Env: env, Mounts: mounts}}
	}
	tests := []struct {
		name    string
		c       *v1.Container
		env     []string
		files   map[string]string // mount target -> file content (single key) or "" for directories
		wantErr string
	}{
		{
			name: "values, keys and whole objects",
			c: ctr("web", []*v1.EnvVar{
				{Name: "A", Source: &v1.EnvVar_Value{Value: "1"}},
				{Name: "MODE", Source: &v1.EnvVar_Config{Config: ref("app", "mode")}},
				{Name: "APP_", Source: &v1.EnvVar_Config{Config: ref("app", "")}},
				{Name: "PW", Source: &v1.EnvVar_Secret{Secret: ref("db", "password")}},
			}, nil),
			env: []string{"A=1", "MODE=prod", "APP_level=info", "APP_mode=prod", "PW=s3cret"},
		},
		{
			name: "mounts",
			c: ctr("web", nil, []*v1.Mount{
				{Path: "/etc/app", Source: &v1.Mount_Config{Config: ref("app", "")}},
				{Path: "/run/pw", Source: &v1.Mount_Secret{Secret: ref("db", "password")}},
			}),
			files: map[string]string{"/etc/app": "", "/run/pw": "s3cret"},
		},
		{name: "missing config", c: ctr("web", []*v1.EnvVar{{Name: "X", Source: &v1.EnvVar_Config{Config: ref("nope", "")}}}, nil), wantErr: "config nope not found"},
		{name: "missing key", c: ctr("web", []*v1.EnvVar{{Name: "X", Source: &v1.EnvVar_Secret{Secret: ref("db", "user")}}}, nil), wantErr: "key user not in db"},
		{name: "host path outside the system namespace", c: ctr("web", nil, []*v1.Mount{{Path: "/x", Source: &v1.Mount_HostPath{HostPath: "/var/log"}}}), wantErr: "only allowed"},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			env, mounts, err := materialize(t.TempDir(), tt.c, d)
			if tt.wantErr != "" {
				if err == nil || !strings.Contains(err.Error(), tt.wantErr) {
					t.Fatalf("err = %v, want %q", err, tt.wantErr)
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			if tt.env != nil && !slices.Equal(env, tt.env) {
				t.Fatalf("env = %v, want %v", env, tt.env)
			}
			for _, m := range mounts {
				want, ok := tt.files[m.Target]
				if !ok || !m.ReadOnly {
					t.Fatalf("unexpected mount %+v", m)
				}
				if want == "" {
					if b, err := os.ReadFile(filepath.Join(m.Source, "mode")); err != nil || string(b) != "prod" {
						t.Fatalf("directory mount %s: %q %v", m.Source, b, err)
					}
				} else if b, err := os.ReadFile(m.Source); err != nil || string(b) != want {
					t.Fatalf("file mount %s: %q %v", m.Source, b, err)
				}
			}
		})
	}
}
