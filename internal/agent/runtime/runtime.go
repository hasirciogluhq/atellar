// Package runtime runs the node's containers through containerd.
//
// Logs: each task's stdout and stderr are fifos read by the Client, which writes them
// as JSON lines to the container's log file. The shim holds the fifos open, so tasks
// keep running when the agent stops; their output waits in the pipe (pipeSize per
// stream, then the container's writes block) and Open re-attaches to every task.
// Output still buffered when a task exits while no agent runs is lost.
package runtime

import (
	"bufio"
	"context"
	"errors"
	"fmt"
	"maps"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/containerd/containerd"
	eventstypes "github.com/containerd/containerd/api/events"
	"github.com/containerd/containerd/cio"
	"github.com/containerd/containerd/errdefs"
	"github.com/containerd/containerd/oci"
	"github.com/containerd/containerd/reference/docker"
	"github.com/containerd/typeurl/v2"
)

const (
	namespace = "atellar"
	fifoRoot  = "/run/atellar/fifo"
	// Internal labels; List strips them.
	logLabel     = "atellar.runtime/log"
	digestLabel  = "atellar.runtime/digest"
	startedLabel = "atellar.runtime/started"
)

// Task is a created task.
type Task struct {
	Pid int
	// CgroupID is the inode of the task's cgroup v2 directory.
	CgroupID uint64
}

// Info describes a container. ExitCode and FinishedAt are set while its exited task
// is kept, until Restart, Stop or Delete.
type Info struct {
	ID          string
	Labels      map[string]string
	Running     bool
	Pid         int
	ExitCode    int
	StartedAt   time.Time
	FinishedAt  time.Time
	ImageDigest string
	CgroupID    uint64
}

// Exit is the exit of a container's main process.
type Exit struct {
	ID   string
	Code int
	At   time.Time
}

// Client manages the containers of the "atellar" containerd namespace. Calls for
// the same container ID must not overlap.
type Client struct {
	cd    *containerd.Client
	mu    sync.Mutex
	tasks map[string]containerd.Task // tasks with attached logs
	logs  map[string]*logFile
}

// Open connects to containerd and re-attaches the logs of every existing task.
func Open(ctx context.Context, address string) (*Client, error) {
	cd, err := containerd.New(address, containerd.WithDefaultNamespace(namespace))
	if err != nil {
		return nil, err
	}
	c := &Client{cd: cd, tasks: map[string]containerd.Task{}, logs: map[string]*logFile{}}
	ctrs, err := cd.Containers(ctx)
	if err != nil {
		cd.Close()
		return nil, err
	}
	for _, ctr := range ctrs {
		labels, err := ctr.Labels(ctx)
		if err != nil {
			c.Close()
			return nil, err
		}
		t, err := ctr.Task(ctx, func(f *cio.FIFOSet) (cio.IO, error) {
			return c.newIO(ctr.ID(), labels[logLabel], f.Config)
		})
		if errdefs.IsNotFound(err) {
			continue
		}
		if err != nil {
			c.Close()
			return nil, err
		}
		c.tasks[ctr.ID()] = t
	}
	return c, nil
}

// Close stops reading logs and disconnects; containers keep running.
func (c *Client) Close() error {
	c.mu.Lock()
	defer c.mu.Unlock()
	for _, t := range c.tasks {
		if io := t.IO(); io != nil {
			io.Close()
			io.Wait()
		}
	}
	for _, l := range c.logs {
		l.close()
	}
	return c.cd.Close()
}

// Pull fetches and unpacks image unless it is present and returns its digest.
func (c *Client) Pull(ctx context.Context, image string) (string, error) {
	ref, err := docker.ParseDockerRef(image)
	if err != nil {
		return "", err
	}
	img, err := c.cd.GetImage(ctx, ref.String())
	switch {
	case errdefs.IsNotFound(err):
		img, err = c.cd.Pull(ctx, ref.String(), containerd.WithPullUnpack)
	case err == nil:
		// An interrupted pull leaves the image without snapshots.
		var unpacked bool
		if unpacked, err = img.IsUnpacked(ctx, ""); err == nil && !unpacked {
			err = img.Unpack(ctx, "")
		}
	}
	if err != nil {
		return "", err
	}
	return img.Target().Digest.String(), nil
}

// Create creates the container and its task without starting it, so the caller can
// set up the task's cgroup before Start. The image must have been pulled.
func (c *Client) Create(ctx context.Context, s Spec) (Task, error) {
	ref, err := docker.ParseDockerRef(s.Image)
	if err != nil {
		return Task{}, err
	}
	img, err := c.cd.GetImage(ctx, ref.String())
	if err != nil {
		return Task{}, err
	}
	labels := maps.Clone(s.Labels)
	if labels == nil {
		labels = map[string]string{}
	}
	labels[logLabel] = s.LogPath
	labels[digestLabel] = img.Target().Digest.String()
	ctr, err := c.cd.NewContainer(ctx, s.ID,
		containerd.WithImage(img),
		containerd.WithNewSnapshot(s.ID, img),
		containerd.WithRuntime(runtimeName(s.Runtime), nil),
		containerd.WithNewSpec(append([]oci.SpecOpts{oci.WithImageConfigArgs(img, s.Args)}, specOpts(s)...)...),
		containerd.WithContainerLabels(labels),
	)
	if err != nil {
		return Task{}, err
	}
	t, err := c.newTask(ctx, ctr)
	if err != nil {
		return Task{}, errors.Join(err, c.Delete(context.WithoutCancel(ctx), s.ID))
	}
	return t, nil
}

// Restart replaces the container's exited task with a new created one; Start runs it.
// The log file keeps growing.
func (c *Client) Restart(ctx context.Context, id string) (Task, error) {
	if t := c.task(id); t != nil {
		if _, err := t.Delete(ctx); err != nil && !errdefs.IsNotFound(err) {
			return Task{}, err
		}
		c.mu.Lock()
		delete(c.tasks, id)
		c.mu.Unlock()
	}
	ctr, err := c.cd.LoadContainer(ctx, id)
	if err != nil {
		return Task{}, err
	}
	return c.newTask(ctx, ctr)
}

// Start starts a task made by Create or Restart.
func (c *Client) Start(ctx context.Context, id string) error {
	t := c.task(id)
	if t == nil {
		return fmt.Errorf("container %s has no task: %w", id, errdefs.ErrNotFound)
	}
	ctr, err := c.cd.LoadContainer(ctx, id)
	if err != nil {
		return err
	}
	if _, err := ctr.SetLabels(ctx, map[string]string{startedLabel: time.Now().UTC().Format(time.RFC3339Nano)}); err != nil {
		return err
	}
	return t.Start(ctx)
}

// Stop sends SIGTERM, then SIGKILL after grace, and deletes the task. The container
// stays for Restart. Stopping a container without a task does nothing.
func (c *Client) Stop(ctx context.Context, id string, grace time.Duration) error {
	t := c.task(id)
	if t == nil {
		return nil
	}
	exited, err := t.Wait(ctx)
	if err == nil {
		err = kill(ctx, t, syscall.SIGTERM)
	}
	if err == nil {
		select {
		case <-exited:
		case <-time.After(grace):
			if err = kill(ctx, t, syscall.SIGKILL); err == nil {
				<-exited
			}
		}
	}
	if err == nil {
		_, err = t.Delete(ctx)
	}
	if err != nil && !errdefs.IsNotFound(err) {
		return err
	}
	c.mu.Lock()
	delete(c.tasks, id)
	c.mu.Unlock()
	return nil
}

func kill(ctx context.Context, t containerd.Task, sig syscall.Signal) error {
	if err := t.Kill(ctx, sig); err != nil && !errdefs.IsNotFound(err) {
		return err
	}
	return nil
}

// Delete kills the task and removes the container, its snapshot, fifos and open log.
// Deleting a missing container is not an error.
func (c *Client) Delete(ctx context.Context, id string) error {
	if err := c.Stop(ctx, id, 0); err != nil {
		return err
	}
	ctr, err := c.cd.LoadContainer(ctx, id)
	if err == nil {
		err = ctr.Delete(ctx, containerd.WithSnapshotCleanup)
	}
	if err != nil && !errdefs.IsNotFound(err) {
		return err
	}
	c.mu.Lock()
	l := c.logs[id]
	delete(c.logs, id)
	c.mu.Unlock()
	if l != nil {
		l.close()
	}
	return os.RemoveAll(filepath.Join(fifoRoot, id))
}

// List returns every container of the namespace.
func (c *Client) List(ctx context.Context) ([]Info, error) {
	ctrs, err := c.cd.Containers(ctx)
	if err != nil {
		return nil, err
	}
	infos := make([]Info, 0, len(ctrs))
	for _, ctr := range ctrs {
		labels, err := ctr.Labels(ctx)
		if err != nil {
			return nil, err
		}
		in := Info{ID: ctr.ID(), Labels: labels, ImageDigest: labels[digestLabel]}
		in.StartedAt, _ = time.Parse(time.RFC3339Nano, labels[startedLabel])
		delete(labels, logLabel)
		delete(labels, digestLabel)
		delete(labels, startedLabel)
		t, err := ctr.Task(ctx, nil)
		if err != nil && !errdefs.IsNotFound(err) {
			return nil, err
		}
		if t != nil {
			st, err := t.Status(ctx)
			if err != nil {
				return nil, err
			}
			switch st.Status {
			case containerd.Running:
				in.Running, in.Pid = true, int(t.Pid())
				if in.CgroupID, err = cgroupID(in.Pid); err != nil {
					return nil, err
				}
			case containerd.Stopped:
				in.ExitCode, in.FinishedAt = int(st.ExitStatus), st.ExitTime
			}
		}
		infos = append(infos, in)
	}
	return infos, nil
}

// Exits streams the exits of containers' main processes. The channel closes when ctx
// ends or the subscription breaks; the caller then subscribes again and reconciles
// with List.
func (c *Client) Exits(ctx context.Context) <-chan Exit {
	evs, errs := c.cd.Subscribe(ctx, `topic=="/tasks/exit",namespace=="`+namespace+`"`)
	out := make(chan Exit)
	go func() {
		defer close(out)
		for {
			select {
			case <-errs:
				return
			case e, ok := <-evs:
				if !ok {
					return
				}
				v, err := typeurl.UnmarshalAny(e.Event)
				te, ok := v.(*eventstypes.TaskExit)
				if err != nil || !ok || te.ID != te.ContainerID { // skip exec processes
					continue
				}
				select {
				case out <- Exit{ID: te.ContainerID, Code: int(te.ExitStatus), At: te.ExitedAt.AsTime()}:
				case <-ctx.Done():
					return
				}
			}
		}
	}()
	return out
}

// Exec runs cmd in the container and returns its exit code; output is discarded.
// When ctx ends first, the process is killed and ctx's error returned.
func (c *Client) Exec(ctx context.Context, id string, cmd []string) (int, error) {
	t := c.task(id)
	if t == nil {
		return 0, fmt.Errorf("container %s has no task: %w", id, errdefs.ErrNotFound)
	}
	spec, err := t.Spec(ctx)
	if err != nil {
		return 0, err
	}
	spec.Process.Args, spec.Process.Terminal = cmd, false
	p, err := t.Exec(ctx, "exec-"+strconv.FormatInt(time.Now().UnixNano(), 36), spec.Process, cio.NullIO)
	if err != nil {
		return 0, err
	}
	bg := context.WithoutCancel(ctx)
	defer p.Delete(bg)
	exited, err := p.Wait(bg)
	if err != nil {
		return 0, err
	}
	if err := p.Start(ctx); err != nil {
		return 0, err
	}
	select {
	case st := <-exited:
		code, _, err := st.Result()
		return int(code), err
	case <-ctx.Done():
		p.Kill(bg, syscall.SIGKILL)
		<-exited
		return 0, ctx.Err()
	}
}

func (c *Client) task(id string) containerd.Task {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.tasks[id]
}

func (c *Client) newTask(ctx context.Context, ctr containerd.Container) (Task, error) {
	labels, err := ctr.Labels(ctx)
	if err != nil {
		return Task{}, err
	}
	id := ctr.ID()
	t, err := ctr.NewTask(ctx, func(string) (cio.IO, error) {
		dir := filepath.Join(fifoRoot, id)
		if err := os.MkdirAll(dir, 0o700); err != nil {
			return nil, err
		}
		return c.newIO(id, labels[logLabel], cio.Config{Stdout: filepath.Join(dir, "stdout"), Stderr: filepath.Join(dir, "stderr")})
	})
	if err != nil {
		return Task{}, err
	}
	c.mu.Lock()
	c.tasks[id] = t
	c.mu.Unlock()
	cg, err := cgroupID(int(t.Pid()))
	return Task{Pid: int(t.Pid()), CgroupID: cg}, err
}

// newIO starts copying a task's fifos into the container's log file, opened once
// per container and shared by all its tasks.
func (c *Client) newIO(id, logPath string, cfg cio.Config) (cio.IO, error) {
	c.mu.Lock()
	l := c.logs[id]
	if l == nil {
		var err error
		if l, err = openLog(logPath); err != nil {
			c.mu.Unlock()
			return nil, err
		}
		c.logs[id] = l
	}
	c.mu.Unlock()
	return newLogIO(cfg, l)
}

// cgroupID returns the inode of pid's cgroup v2 directory, which is the id eBPF
// programs see (bpf_get_current_cgroup_id).
func cgroupID(pid int) (uint64, error) {
	f, err := os.Open(fmt.Sprintf("/proc/%d/cgroup", pid))
	if err != nil {
		return 0, err
	}
	defer f.Close()
	sc := bufio.NewScanner(f)
	for sc.Scan() {
		if path, ok := strings.CutPrefix(sc.Text(), "0::"); ok {
			var st syscall.Stat_t
			if err := syscall.Stat(filepath.Join("/sys/fs/cgroup", path), &st); err != nil {
				return 0, err
			}
			return st.Ino, nil
		}
	}
	return 0, fmt.Errorf("pid %d has no cgroup v2 entry", pid)
}
