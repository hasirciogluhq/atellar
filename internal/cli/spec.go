package cli

import (
	"fmt"
	"strconv"
	"strings"

	"github.com/spf13/pflag"
	"google.golang.org/protobuf/reflect/protoreflect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

// specFlags are the flags of every command that creates containers:
// containers, deployments, daemonsets, jobs and cronjobs.
type specFlags struct {
	image, workdir, restart               string
	command, args                         []string
	env, envConfig, envSecret             []string
	mountConfig, mountSecret, mountHost   []string
	cpu, cpuLimit, memory, memoryLimit    string
	pids                                  int64
	bandwidth                             string
	startup, liveness, readiness          string
	hostNetwork, privileged               bool
	labels, clusterSelector, nodeSelector []string
}

func (s *specFlags) add(f *pflag.FlagSet) {
	f.StringVar(&s.image, "image", "", "container image (required)")
	f.StringSliceVar(&s.command, "command", nil, "entrypoint override, comma-separated")
	f.StringSliceVar(&s.args, "args", nil, "arguments override, comma-separated")
	f.StringVar(&s.workdir, "workdir", "", "working directory")
	f.StringArrayVar(&s.env, "env", nil, "environment variable NAME=VALUE (repeatable)")
	f.StringArrayVar(&s.envConfig, "env-config", nil, "NAME=CONFIG/KEY, or NAME=CONFIG for every key prefixed with NAME (repeatable)")
	f.StringArrayVar(&s.envSecret, "env-secret", nil, "NAME=SECRET/KEY, or NAME=SECRET for every key prefixed with NAME (repeatable)")
	f.StringArrayVar(&s.mountConfig, "mount-config", nil, "PATH=CONFIG[/KEY]: a Config as a directory, or one key as a file (repeatable)")
	f.StringArrayVar(&s.mountSecret, "mount-secret", nil, "PATH=SECRET[/KEY] (repeatable)")
	f.StringArrayVar(&s.mountHost, "mount-host", nil, "PATH=HOSTPATH[:ro], system namespace only (repeatable)")
	f.StringVar(&s.cpu, "cpu", "", "CPU request for scheduling (500m, 2)")
	f.StringVar(&s.cpuLimit, "cpu-limit", "", "CPU limit")
	f.StringVar(&s.memory, "memory", "", "memory request for scheduling (256Mi, 1Gi)")
	f.StringVar(&s.memoryLimit, "memory-limit", "", "memory limit")
	f.Int64Var(&s.pids, "pids-limit", 0, "process limit")
	f.StringVar(&s.bandwidth, "bandwidth", "", "egress limit in bits per second (100M, 1G)")
	f.StringVar(&s.restart, "restart", "", "restart policy: always, on-failure or no")
	f.StringVar(&s.startup, "startup-probe", "", "http:PORT/PATH, tcp:PORT or exec:COMMAND")
	f.StringVar(&s.liveness, "liveness-probe", "", "http:PORT/PATH, tcp:PORT or exec:COMMAND")
	f.StringVar(&s.readiness, "readiness-probe", "", "http:PORT/PATH, tcp:PORT or exec:COMMAND")
	f.BoolVar(&s.hostNetwork, "host-network", false, "use the node's network (system namespace only)")
	f.BoolVar(&s.privileged, "privileged", false, "all capabilities and devices (system namespace only)")
	f.StringSliceVar(&s.labels, "label", nil, "container labels k=v (Service and NetworkPolicy selectors match them)")
	f.StringSliceVar(&s.clusterSelector, "cluster-selector", nil, "cluster labels k=v the workload must run in")
	f.StringSliceVar(&s.nodeSelector, "node-selector", nil, "node labels k=v the containers must run on")
}

// template builds the container template and placement from the flags.
func (s *specFlags) template() (*v1.Template, *v1.Placement, error) {
	if s.image == "" {
		return nil, nil, fmt.Errorf("--image is required")
	}
	spec := &v1.ContainerSpec{
		Image: s.image, Command: s.command, Args: s.args, WorkingDir: s.workdir,
		HostNetwork: s.hostNetwork, Privileged: s.privileged, Resources: &v1.Resources{PidsLimit: s.pids},
	}
	var err error
	r := spec.Resources
	for _, q := range []struct {
		v     string
		dst   *int64
		parse func(string) (int64, error)
	}{
		{s.cpu, &r.CpuRequestMillis, parseCPU}, {s.cpuLimit, &r.CpuLimitMillis, parseCPU},
		{s.memory, &r.MemoryRequestBytes, parseBytes}, {s.memoryLimit, &r.MemoryLimitBytes, parseBytes},
		{s.bandwidth, &r.BandwidthBps, parseBytes},
	} {
		if q.v != "" {
			if *q.dst, err = q.parse(q.v); err != nil {
				return nil, nil, err
			}
		}
	}
	if s.restart != "" {
		p, err := parseEnum[v1.RestartPolicy](s.restart)
		if err != nil {
			return nil, nil, err
		}
		spec.RestartPolicy = p
	}
	for _, kv := range s.env {
		name, value, _ := strings.Cut(kv, "=")
		spec.Env = append(spec.Env, &v1.EnvVar{Name: name, Source: &v1.EnvVar_Value{Value: value}})
	}
	for _, refs := range []struct {
		list   []string
		secret bool
	}{{s.envConfig, false}, {s.envSecret, true}} {
		for _, kv := range refs.list {
			name, ref, err := parseRef(kv)
			if err != nil {
				return nil, nil, err
			}
			e := &v1.EnvVar{Name: name, Source: &v1.EnvVar_Config{Config: ref}}
			if refs.secret {
				e.Source = &v1.EnvVar_Secret{Secret: ref}
			}
			spec.Env = append(spec.Env, e)
		}
	}
	for _, refs := range []struct {
		list   []string
		secret bool
	}{{s.mountConfig, false}, {s.mountSecret, true}} {
		for _, kv := range refs.list {
			path, ref, err := parseRef(kv)
			if err != nil {
				return nil, nil, err
			}
			m := &v1.Mount{Path: path, Source: &v1.Mount_Config{Config: ref}, ReadOnly: true}
			if refs.secret {
				m.Source = &v1.Mount_Secret{Secret: ref}
			}
			spec.Mounts = append(spec.Mounts, m)
		}
	}
	for _, kv := range s.mountHost {
		path, host, ok := strings.Cut(kv, "=")
		if !ok {
			return nil, nil, fmt.Errorf("--mount-host %q: want PATH=HOSTPATH[:ro]", kv)
		}
		host, ro := strings.CutSuffix(host, ":ro")
		spec.Mounts = append(spec.Mounts, &v1.Mount{Path: path, Source: &v1.Mount_HostPath{HostPath: host}, ReadOnly: ro})
	}
	for _, p := range []struct {
		v   string
		dst **v1.Probe
	}{{s.startup, &spec.StartupProbe}, {s.liveness, &spec.LivenessProbe}, {s.readiness, &spec.ReadinessProbe}} {
		if p.v != "" {
			if *p.dst, err = parseProbe(p.v); err != nil {
				return nil, nil, err
			}
		}
	}
	labels, err := parseMap(s.labels)
	if err != nil {
		return nil, nil, err
	}
	cs, err := parseMap(s.clusterSelector)
	if err != nil {
		return nil, nil, err
	}
	nsel, err := parseMap(s.nodeSelector)
	if err != nil {
		return nil, nil, err
	}
	return &v1.Template{Labels: labels, Spec: spec}, &v1.Placement{ClusterSelector: cs, NodeSelector: nsel}, nil
}

// parseRef reads NAME=OBJECT[/KEY].
func parseRef(kv string) (string, *v1.KeyRef, error) {
	name, ref, ok := strings.Cut(kv, "=")
	if !ok || name == "" || ref == "" {
		return "", nil, fmt.Errorf("%q: want NAME=OBJECT[/KEY]", kv)
	}
	obj, key, _ := strings.Cut(ref, "/")
	return name, &v1.KeyRef{Name: obj, Key: key}, nil
}

// parseProbe reads http:PORT/PATH, tcp:PORT or exec:COMMAND.
func parseProbe(s string) (*v1.Probe, error) {
	typ, arg, _ := strings.Cut(s, ":")
	switch typ {
	case "exec":
		return &v1.Probe{Handler: &v1.Probe_Exec{Exec: &v1.ExecAction{Command: strings.Fields(arg)}}}, nil
	case "tcp":
		port, err := strconv.Atoi(arg)
		if err != nil {
			return nil, fmt.Errorf("probe %q: %w", s, err)
		}
		return &v1.Probe{Handler: &v1.Probe_Tcp{Tcp: &v1.TCPSocketAction{Port: int32(port)}}}, nil
	case "http":
		p, path, _ := strings.Cut(arg, "/")
		port, err := strconv.Atoi(p)
		if err != nil {
			return nil, fmt.Errorf("probe %q: %w", s, err)
		}
		return &v1.Probe{Handler: &v1.Probe_Http{Http: &v1.HTTPGetAction{Port: int32(port), Path: "/" + path}}}, nil
	}
	return nil, fmt.Errorf("probe %q: want http:PORT/PATH, tcp:PORT or exec:COMMAND", s)
}

// parseMap reads k=v pairs.
func parseMap(pairs []string) (map[string]string, error) {
	if len(pairs) == 0 {
		return nil, nil
	}
	m := map[string]string{}
	for _, kv := range pairs {
		k, v, ok := strings.Cut(kv, "=")
		if !ok || k == "" {
			return nil, fmt.Errorf("%q: want key=value", kv)
		}
		m[k] = v
	}
	return m, nil
}

// parseCPU reads cores ("2", "0.5") or millicores ("500m").
func parseCPU(s string) (int64, error) {
	if m, ok := strings.CutSuffix(s, "m"); ok {
		return strconv.ParseInt(m, 10, 64)
	}
	f, err := strconv.ParseFloat(s, 64)
	if err != nil {
		return 0, fmt.Errorf("CPU %q: %w", s, err)
	}
	return int64(f * 1000), nil
}

// parseBytes reads a quantity with an optional SI (K, M, G, T) or binary
// (Ki, Mi, Gi, Ti) suffix.
func parseBytes(s string) (int64, error) {
	units := []struct {
		suffix string
		mul    int64
	}{{"Ki", 1 << 10}, {"Mi", 1 << 20}, {"Gi", 1 << 30}, {"Ti", 1 << 40}, {"K", 1e3}, {"M", 1e6}, {"G", 1e9}, {"T", 1e12}}
	for _, u := range units {
		if n, ok := strings.CutSuffix(s, u.suffix); ok {
			v, err := strconv.ParseInt(n, 10, 64)
			if err != nil {
				return 0, fmt.Errorf("quantity %q: %w", s, err)
			}
			return v * u.mul, nil
		}
	}
	v, err := strconv.ParseInt(s, 10, 64)
	if err != nil {
		return 0, fmt.Errorf("quantity %q: %w", s, err)
	}
	return v, nil
}

// parseEnum reads an enum value by its short name: "on-failure" for
// RESTART_POLICY_ON_FAILURE.
func parseEnum[E interface {
	~int32
	protoreflect.Enum
}](s string) (E, error) {
	var zero E
	values := zero.Descriptor().Values()
	prefix := strings.TrimSuffix(string(values.Get(0).Name()), "UNSPECIFIED")
	name := prefix + strings.ToUpper(strings.ReplaceAll(s, "-", "_"))
	if v := values.ByName(protoreflect.Name(name)); v != nil && v.Number() != 0 {
		return E(v.Number()), nil
	}
	var names []string
	for i := 1; i < values.Len(); i++ {
		names = append(names, strings.ToLower(strings.ReplaceAll(strings.TrimPrefix(string(values.Get(i).Name()), prefix), "_", "-")))
	}
	return zero, fmt.Errorf("%q is not one of %s", s, strings.Join(names, ", "))
}

func parseInt32(s string) (int32, error) {
	n, err := strconv.ParseInt(s, 10, 32)
	return int32(n), err
}
