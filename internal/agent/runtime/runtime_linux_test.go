package runtime

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	goruntime "runtime"
	"strconv"
	"strings"
	"syscall"
	"testing"
	"time"

	"golang.org/x/sys/unix"
)

const (
	socket    = "/run/containerd/containerd.sock"
	testImage = "docker.io/library/busybox:1.37"
)

// open connects to the local containerd and pulls the test image; it skips the test
// without root or containerd.
func open(t *testing.T) *Client {
	t.Helper()
	if os.Geteuid() != 0 {
		t.Skip("needs root")
	}
	if _, err := os.Stat(socket); err != nil {
		t.Skip("no containerd socket")
	}
	c, err := Open(context.Background(), socket)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { c.Close() })
	if _, err := c.Pull(context.Background(), testImage); err != nil {
		t.Fatal(err)
	}
	return c
}

// run creates and starts a busybox container running script and deletes it at cleanup.
func run(t *testing.T, c *Client, s Spec, script string) (Spec, Task) {
	t.Helper()
	ctx := context.Background()
	s.ID = strings.NewReplacer("/", "-", " ", "-").Replace(t.Name())
	s.Image = testImage
	s.Command = []string{"sh", "-c", script}
	if s.LogPath == "" {
		s.LogPath = filepath.Join(t.TempDir(), "c.log")
	}
	task, err := c.Create(ctx, s)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := c.Delete(context.Background(), s.ID); err != nil {
			t.Error(err)
		}
	})
	if err := c.Start(ctx, s.ID); err != nil {
		t.Fatal(err)
	}
	return s, task
}

// waitExit waits for the exit event of id.
func waitExit(t *testing.T, exits <-chan Exit, id string) Exit {
	t.Helper()
	timeout := time.After(20 * time.Second)
	for {
		select {
		case e := <-exits:
			if e.ID == id {
				return e
			}
		case <-timeout:
			t.Fatalf("no exit of %s", id)
		}
	}
}

func logText(t *testing.T, path string) string {
	t.Helper()
	var b strings.Builder
	for _, e := range readLog(t, path) {
		b.WriteString(e.Log)
	}
	return b.String()
}

// waitLog waits until the log at path contains s.
func waitLog(t *testing.T, path, s string) {
	t.Helper()
	for range 200 {
		if _, err := os.Stat(path); err == nil && strings.Contains(logText(t, path), s) {
			return
		}
		time.Sleep(50 * time.Millisecond)
	}
	t.Fatalf("log %s never contained %q", path, s)
}

func info(t *testing.T, c *Client, id string) Info {
	t.Helper()
	infos, err := c.List(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	for _, in := range infos {
		if in.ID == id {
			return in
		}
	}
	t.Fatalf("%s not listed", id)
	return Info{}
}

func TestPull(t *testing.T) {
	c := open(t)
	for _, ref := range []string{testImage, "busybox:1.37"} {
		d, err := c.Pull(context.Background(), ref)
		if err != nil || !strings.HasPrefix(d, "sha256:") {
			t.Errorf("Pull(%s) = %q, %v", ref, d, err)
		}
	}
}

func TestRun(t *testing.T) {
	c := open(t)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	exits := c.Exits(ctx)
	dir := t.TempDir()
	if err := os.WriteFile(filepath.Join(dir, "key"), []byte("value"), 0o644); err != nil {
		t.Fatal(err)
	}
	s, task := run(t, c, Spec{
		Env:              []string{"FOO=bar"},
		Args:             []string{"x", "arg1"},
		WorkingDir:       "/tmp",
		Mounts:           []Mount{{Source: dir, Target: "/config", ReadOnly: true}},
		CPURequestMillis: 250,
		CPULimitMillis:   500,
		MemoryLimitBytes: 32 << 20,
		PidsLimit:        50,
		Labels:           map[string]string{"atellar.io/name": "web"},
		Hostname:         "web-1",
	}, `echo "env=$FOO args=$0,$1 cwd=$(pwd) host=$(hostname) cfg=$(cat /config/key)"
echo oops >&2
touch /config/x 2>/dev/null || echo readonly
sleep 1; exit 3`)

	if task.Pid == 0 || task.CgroupID == 0 {
		t.Fatalf("task %+v", task)
	}
	cg, err := os.ReadFile(fmt.Sprintf("/proc/%d/cgroup", task.Pid))
	if err != nil {
		t.Fatal(err)
	}
	cgdir := filepath.Join("/sys/fs/cgroup", strings.TrimPrefix(strings.TrimSpace(string(cg)), "0::"))
	var st syscall.Stat_t
	if err := syscall.Stat(cgdir, &st); err != nil || st.Ino != task.CgroupID {
		t.Errorf("cgroup %s inode %d, task %d: %v", cgdir, st.Ino, task.CgroupID, err)
	}
	for file, want := range map[string]string{"memory.max": "33554432", "memory.swap.max": "0", "pids.max": "50", "cpu.max": "50000 100000"} {
		b, err := os.ReadFile(filepath.Join(cgdir, file))
		if err != nil || strings.TrimSpace(string(b)) != want {
			t.Errorf("%s = %q, want %q (%v)", file, b, want, err)
		}
	}
	if in := info(t, c, s.ID); !in.Running || in.Pid != task.Pid || in.CgroupID != task.CgroupID || in.StartedAt.IsZero() {
		t.Errorf("running info %+v", in)
	}

	e := waitExit(t, exits, s.ID)
	if e.Code != 3 || e.At.IsZero() {
		t.Errorf("exit %+v", e)
	}
	in := info(t, c, s.ID)
	if in.Running || in.ExitCode != 3 || in.FinishedAt.IsZero() || !strings.HasPrefix(in.ImageDigest, "sha256:") {
		t.Errorf("exited info %+v", in)
	}
	if len(in.Labels) != 1 || in.Labels["atellar.io/name"] != "web" {
		t.Errorf("labels %v", in.Labels)
	}

	waitLog(t, s.LogPath, "readonly\n")
	entries := readLog(t, s.LogPath)
	want := map[string]string{
		"env=bar args=x,arg1 cwd=/tmp host=web-1 cfg=value\n": "stdout",
		"oops\n":     "stderr",
		"readonly\n": "stdout",
	}
	for _, e := range entries {
		if stream, ok := want[e.Log]; ok && stream == e.Stream {
			delete(want, e.Log)
		}
	}
	if len(want) > 0 {
		t.Errorf("log %+v lacks %v", entries, want)
	}
}

func TestRestartAppendsLog(t *testing.T) {
	c := open(t)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	exits := c.Exits(ctx)
	s, _ := run(t, c, Spec{}, `echo run-$(cat /proc/sys/kernel/random/uuid)`)
	waitExit(t, exits, s.ID)
	if _, err := c.Restart(ctx, s.ID); err != nil {
		t.Fatal(err)
	}
	if err := c.Start(ctx, s.ID); err != nil {
		t.Fatal(err)
	}
	waitExit(t, exits, s.ID)
	if _, err := c.Restart(ctx, s.ID); err != nil { // flushes the second task's log
		t.Fatal(err)
	}
	if n := strings.Count(logText(t, s.LogPath), "run-"); n != 2 {
		t.Errorf("log has %d runs, want 2", n)
	}
}

func TestStop(t *testing.T) {
	c := open(t)
	tests := []struct {
		name     string
		script   string
		grace    time.Duration
		minTime  time.Duration
		maxTime  time.Duration
		wantCode int
	}{
		{"handles TERM", `trap 'echo term; exit 3' TERM; echo ready; while true; do sleep 0.1; done`, 10 * time.Second, 0, 5 * time.Second, 3},
		// pid 1 has no default signal handlers, so TERM is ignored.
		{"ignores TERM", `echo ready; exec sleep 1000`, time.Second, time.Second, 5 * time.Second, 137},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()
			exits := c.Exits(ctx)
			s, _ := run(t, c, Spec{}, tt.script)
			waitLog(t, s.LogPath, "ready\n")
			start := time.Now()
			if err := c.Stop(ctx, s.ID, tt.grace); err != nil {
				t.Fatal(err)
			}
			if d := time.Since(start); d < tt.minTime || d > tt.maxTime {
				t.Errorf("stop took %v", d)
			}
			if e := waitExit(t, exits, s.ID); e.Code != tt.wantCode {
				t.Errorf("exit code %d, want %d", e.Code, tt.wantCode)
			}
			if in := info(t, c, s.ID); in.Running || in.Pid != 0 {
				t.Errorf("stopped info %+v", in)
			}
			if err := c.Stop(ctx, s.ID, 0); err != nil {
				t.Errorf("second stop: %v", err)
			}
			// The container stays and can run again.
			if _, err := c.Restart(ctx, s.ID); err != nil {
				t.Fatal(err)
			}
			if err := c.Start(ctx, s.ID); err != nil {
				t.Fatal(err)
			}
			if !info(t, c, s.ID).Running {
				t.Error("not running after restart")
			}
		})
	}
}

func TestDelete(t *testing.T) {
	c := open(t)
	ctx := context.Background()
	s, _ := run(t, c, Spec{}, `exec sleep 1000`)
	for range 2 {
		if err := c.Delete(ctx, s.ID); err != nil {
			t.Fatal(err)
		}
	}
	infos, err := c.List(ctx)
	if err != nil {
		t.Fatal(err)
	}
	for _, in := range infos {
		if in.ID == s.ID {
			t.Errorf("%s still listed", s.ID)
		}
	}
	if _, err := os.Stat(filepath.Join(fifoRoot, s.ID)); !errors.Is(err, os.ErrNotExist) {
		t.Errorf("fifo dir left: %v", err)
	}
	if err := c.Delete(ctx, "missing"); err != nil {
		t.Errorf("deleting a missing container: %v", err)
	}
}

func TestExec(t *testing.T) {
	c := open(t)
	s, _ := run(t, c, Spec{}, `exec sleep 1000`)
	tests := []struct {
		name    string
		cmd     []string
		timeout time.Duration
		want    int
		wantErr error
	}{
		{"success", []string{"true"}, 5 * time.Second, 0, nil},
		{"failure", []string{"sh", "-c", "echo out; exit 7"}, 5 * time.Second, 7, nil},
		{"timeout", []string{"sleep", "10"}, 300 * time.Millisecond, 0, context.DeadlineExceeded},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(context.Background(), tt.timeout)
			defer cancel()
			start := time.Now()
			code, err := c.Exec(ctx, s.ID, tt.cmd)
			if code != tt.want || !errors.Is(err, tt.wantErr) {
				t.Errorf("Exec = %d, %v; want %d, %v", code, err, tt.want, tt.wantErr)
			}
			if d := time.Since(start); d > tt.timeout+2*time.Second {
				t.Errorf("exec took %v", d)
			}
		})
	}
}

// newNetNS creates a network namespace bound to a file.
func newNetNS(t *testing.T) string {
	path := filepath.Join(t.TempDir(), "netns")
	if err := os.WriteFile(path, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	errc := make(chan error)
	go func() {
		// The thread is never unlocked, so it exits with the goroutine and its namespace.
		goruntime.LockOSThread()
		if err := unix.Unshare(unix.CLONE_NEWNET); err != nil {
			errc <- err
			return
		}
		errc <- unix.Mount(fmt.Sprintf("/proc/self/task/%d/ns/net", unix.Gettid()), path, "", unix.MS_BIND, "")
	}()
	if err := <-errc; err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { unix.Unmount(path, unix.MNT_DETACH) })
	return path
}

func TestNetNS(t *testing.T) {
	c := open(t)
	path := newNetNS(t)
	tests := []struct {
		name  string
		netns string
		want  string // namespace file whose inode the container must see
	}{
		{"joined", path, path},
		{"host", "", "/proc/self/ns/net"},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			s, _ := run(t, c, Spec{NetNS: tt.netns}, `echo "ns=$(readlink /proc/self/ns/net)"`)
			var st syscall.Stat_t
			if err := syscall.Stat(tt.want, &st); err != nil {
				t.Fatal(err)
			}
			waitLog(t, s.LogPath, fmt.Sprintf("ns=net:[%d]\n", st.Ino))
		})
	}
}

func TestLogRotation(t *testing.T) {
	c := open(t)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	exits := c.Exits(ctx)
	// 25000 lines of 1000 bytes: about 27MB of JSON.
	s, _ := run(t, c, Spec{}, `yes $(head -c 999 /dev/zero | tr '\000' x) | head -n 25000; echo done`)
	waitExit(t, exits, s.ID)
	waitLog(t, s.LogPath, "done\n")
	for _, p := range []string{s.LogPath, s.LogPath + ".1", s.LogPath + ".2"} {
		fi, err := os.Stat(p)
		if err != nil || fi.Size() > maxLogSize {
			t.Errorf("%s: %v %v", p, fi, err)
		}
	}
	lines := 0
	for _, p := range []string{s.LogPath + ".2", s.LogPath + ".1", s.LogPath} {
		lines += len(readLog(t, p))
	}
	if lines != 25001 {
		t.Errorf("%d lines, want 25001", lines)
	}
}

// TestReattach replaces the Client while a container writes and checks that no line
// is lost and the container keeps running.
func TestReattach(t *testing.T) {
	c := open(t)
	ctx := context.Background()
	s := Spec{
		ID:      "TestReattach",
		Image:   testImage,
		Command: []string{"sh", "-c", `i=0; while true; do echo $i; i=$((i+1)); sleep 0.01; done`},
		LogPath: filepath.Join(t.TempDir(), "c.log"),
	}
	if _, err := c.Create(ctx, s); err != nil {
		t.Fatal(err)
	}
	if err := c.Start(ctx, s.ID); err != nil {
		t.Fatal(err)
	}
	waitLog(t, s.LogPath, "\n20\n")
	if err := c.Close(); err != nil {
		t.Fatal(err)
	}
	time.Sleep(time.Second)
	c2, err := Open(ctx, socket)
	if err != nil {
		t.Fatal(err)
	}
	defer c2.Close()
	defer c2.Delete(ctx, s.ID)
	waitLog(t, s.LogPath, "\n200\n")
	if err := c2.Stop(ctx, s.ID, 0); err != nil {
		t.Fatal(err)
	}
	for i, line := range strings.Split(strings.TrimSuffix(logText(t, s.LogPath), "\n"), "\n") {
		if line != strconv.Itoa(i) {
			t.Fatalf("line %d is %q", i, line)
		}
	}
}
