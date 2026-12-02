package cli

import (
	"bytes"
	"context"
	"io"
	"log/slog"
	"net"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/hasirciogluhq/atellar/client"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/host"
	"github.com/hasirciogluhq/atellar/internal/hub"
	"github.com/hasirciogluhq/atellar/internal/manager"
	"github.com/hasirciogluhq/atellar/internal/store/memory"
)

// TestKindMethods checks that every standard verb finds its client method.
func TestKindMethods(t *testing.T) {
	c, err := client.New("127.0.0.1:1", "x", pkiPEM(t))
	if err != nil {
		t.Fatal(err)
	}
	for _, k := range kinds {
		verbs := map[string]string{"list": "List" + k.plural, "get": "Get" + k.singular, "watch": "Watch" + k.plural, "delete": "Delete" + k.singular}
		std := k.std
		if std == nil {
			std = []string{"list", "get", "watch", "delete"}
		}
		for _, v := range std {
			if !reflect.ValueOf(k.service(c)).MethodByName(verbs[v]).IsValid() {
				t.Errorf("%s: no method %s", k.noun, verbs[v])
			}
		}
	}
}

// pkiPEM is any parseable certificate, enough to build a client.
func pkiPEM(t *testing.T) []byte {
	t.Helper()
	h, err := hub.New(context.Background(), testHubConfig(t), memory.New(), slog.New(slog.NewTextHandler(io.Discard, nil)))
	if err != nil {
		t.Fatal(err)
	}
	return h.CAPEM()
}

func testHubConfig(t *testing.T) hub.Config {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	addr := ln.Addr().String()
	ln.Close()
	cfg := hub.DefaultConfig()
	cfg.Listen, cfg.AdminToken, cfg.SecretKeys = addr, "admin", [][]byte{bytes.Repeat([]byte{1}, 32)}
	return cfg
}

// TestOperatorFlow drives the CLI against a Hub: log in, create and change
// objects, read them back.
func TestOperatorFlow(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	t.Cleanup(cancel)
	cfg := testHubConfig(t)
	h, err := hub.New(ctx, cfg, memory.New(), slog.New(slog.NewTextHandler(io.Discard, nil)))
	if err != nil {
		t.Fatal(err)
	}
	go func() { _ = h.Run(ctx) }()
	t.Setenv("ATELLAR_CONFIG", filepath.Join(t.TempDir(), "config.json"))

	run := func(args ...string) (string, error) {
		var out bytes.Buffer
		root := NewRoot(&out, host.Host{})
		root.SetArgs(args)
		err := root.ExecuteContext(ctx)
		return out.String(), err
	}
	deadline := time.Now().Add(10 * time.Second)
	for {
		_, err := run("login", "--hub", cfg.Listen, "--token", "admin", "--ca-cert-hash", h.CAHash(), "--name", "test")
		if err == nil {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal(err)
		}
		time.Sleep(50 * time.Millisecond)
	}

	// A cluster with a connected Manager, joined through the CLI.
	out, err := run("join-tokens", "create", "--kind", "manager", "--cluster", "eu")
	if err != nil {
		t.Fatal(err)
	}
	f := strings.Fields(out) // atellar manager join --hub <hub> --token T --ca-cert-hash H
	creds := filepath.Join(t.TempDir(), "manager.json")
	if _, err := run("manager", "join", "--hub", cfg.Listen, "--token", f[6], "--ca-cert-hash", f[8], "--credentials", creds); err != nil {
		t.Fatal(err)
	}
	mcfg := manager.Config{Listen: testHubConfig(t).Listen, CredentialsPath: creds}
	mcfg.Advertise = mcfg.Listen
	m, err := manager.New(mcfg, memory.New(), slog.New(slog.NewTextHandler(io.Discard, nil)))
	if err != nil {
		t.Fatal(err)
	}
	go func() { _ = m.Run(ctx) }()
	for deadline := time.Now().Add(10 * time.Second); ; {
		out, _ := run("clusters", "list")
		if strings.Contains(out, "eu    yes") {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("cluster not connected: %s", out)
		}
		time.Sleep(50 * time.Millisecond)
	}

	steps := []struct {
		args    []string
		want    string // substring of the output
		wantErr string
	}{
		{[]string{"whoami"}, "admin", ""},
		{[]string{"contexts", "list"}, "* ", ""},
		{[]string{"namespaces", "create", "web", "--label", "team=a"}, "web", ""},
		{[]string{"namespaces", "create", "bad", "--type", "public"}, "", `"public" is not one of default, private`},
		{[]string{"namespaces", "list", "-l", "team=a"}, "default", ""},
		{[]string{"configs", "create", "app", "-n", "web", "--from-literal", "mode=prod"}, "app", ""},
		{[]string{"deployments", "create", "api", "-n", "web", "--image", "nginx", "--replicas", "2", "--cpu", "250m", "--memory", "64Mi",
			"--env", "A=1", "--env-config", "MODE=app/mode", "--readiness-probe", "http:80/healthz"}, "0/2", ""},
		{[]string{"deployments", "scale", "api", "3", "-n", "web"}, "0/3", ""},
		{[]string{"deployments", "set-image", "api", "nginx:1.27", "-n", "web"}, "nginx:1.27", ""},
		{[]string{"deployments", "get", "api", "-n", "web"}, `"250"`, ""},
		{[]string{"-o", "json", "deployments", "list", "-n", "web"}, `"nginx:1.27"`, ""},
		{[]string{"services", "create", "api", "-n", "web", "--selector", "app=api", "--port", "http:80:8080"}, "80:8080/tcp", ""},
		{[]string{"clusters", "label", "eu", "region=eu"}, "eu", ""},
		{[]string{"deployments", "delete", "api", "-n", "web"}, "api deleted", ""},
		{[]string{"deployments", "get", "api", "-n", "web"}, "", "not_found"},
	}
	for _, s := range steps {
		out, err := run(s.args...)
		if s.wantErr != "" {
			if err == nil || !strings.Contains(err.Error(), s.wantErr) {
				t.Fatalf("%v: err = %v, want %q", s.args, err, s.wantErr)
			}
			continue
		}
		if err != nil {
			t.Fatalf("%v: %v", s.args, err)
		}
		if !strings.Contains(out, s.want) {
			t.Fatalf("%v: output %q does not contain %q", s.args, out, s.want)
		}
	}

	// A context whose API key is a third into its lifetime gets a new key
	// on the next command, and keeps working with it.
	if _, err := run("users", "create", "ops"); err != nil {
		t.Fatal(err)
	}
	key, err := run("api-keys", "create", "--user", "ops")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := run("login", "--hub", cfg.Listen, "--token", strings.TrimSpace(key), "--ca-cert-hash", h.CAHash(), "--name", "ops"); err != nil {
		t.Fatal(err)
	}
	if err := editConfig(func(c *cliConfig) error {
		c.Contexts["ops"].Renewed = time.Now().Add(-auth.KeyTTL / 2)
		return nil
	}); err != nil {
		t.Fatal(err)
	}
	if out, err := run("whoami"); err != nil || !strings.Contains(out, "ops") {
		t.Fatalf("whoami = %q, %v", out, err)
	}
	c, _, err := loadConfig()
	if err != nil {
		t.Fatal(err)
	}
	if ops := c.Contexts["ops"]; ops.Token == strings.TrimSpace(key) || time.Since(ops.Renewed) > time.Minute {
		t.Fatalf("key not renewed: %+v", ops)
	}
	if out, err := run("whoami"); err != nil || !strings.Contains(out, "ops") {
		t.Fatalf("whoami with the renewed key = %q, %v", out, err)
	}
}
