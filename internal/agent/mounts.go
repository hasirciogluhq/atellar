package agent

import (
	"bytes"
	"fmt"
	"maps"
	"os"
	"path/filepath"
	"slices"
	"strconv"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/agent/runtime"
	"github.com/hasirciogluhq/atellar/internal/auth"
)

// data is the Configs and Secrets on this node by "<namespace>/<name>".
type data struct {
	configs map[string]*v1.Config
	secrets map[string]*v1.Secret
}

// values returns the keys of a referenced Config or Secret.
func (d data) values(namespace string, ref *v1.KeyRef, secret bool) (map[string][]byte, error) {
	key := namespace + "/" + ref.GetName()
	out := map[string][]byte{}
	if secret {
		s := d.secrets[key]
		if s == nil {
			return nil, fmt.Errorf("secret %s not found", ref.GetName())
		}
		maps.Copy(out, s.GetData())
	} else {
		c := d.configs[key]
		if c == nil {
			return nil, fmt.Errorf("config %s not found", ref.GetName())
		}
		for k, v := range c.GetData() {
			out[k] = []byte(v)
		}
	}
	if ref.GetKey() == "" {
		return out, nil
	}
	v, ok := out[ref.GetKey()]
	if !ok {
		return nil, fmt.Errorf("key %s not in %s", ref.GetKey(), ref.GetName())
	}
	return map[string][]byte{ref.GetKey(): v}, nil
}

// materialize resolves a container's env and mounts. Config and Secret
// files go under dir, which is on tmpfs, so Secrets never reach a disk.
// An env var naming a whole object expands to one variable per key, with
// the env var's name as prefix. Files are rewritten in place, so a running
// container sees updated objects in mounted directories and files.
func materialize(dir string, c *v1.Container, d data) (env []string, mounts []runtime.Mount, err error) {
	ns := c.GetMeta().GetNamespace()
	for _, e := range c.GetSpec().GetEnv() {
		ref, secret := e.GetConfig(), false
		if ref == nil {
			ref, secret = e.GetSecret(), true
		}
		if ref == nil {
			env = append(env, e.GetName()+"="+e.GetValue())
			continue
		}
		vals, err := d.values(ns, ref, secret)
		if err != nil {
			return nil, nil, err
		}
		if ref.GetKey() != "" {
			env = append(env, e.GetName()+"="+string(vals[ref.GetKey()]))
			continue
		}
		for _, k := range slices.Sorted(maps.Keys(vals)) {
			env = append(env, e.GetName()+k+"="+string(vals[k]))
		}
	}
	for i, m := range c.GetSpec().GetMounts() {
		if hp := m.GetHostPath(); hp != "" {
			if ns != auth.SystemNamespace {
				return nil, nil, fmt.Errorf("host path mounts are only allowed in %s", auth.SystemNamespace)
			}
			mounts = append(mounts, runtime.Mount{Source: hp, Target: m.GetPath(), ReadOnly: m.GetReadOnly()})
			continue
		}
		ref, secret := m.GetConfig(), false
		if ref == nil {
			ref, secret = m.GetSecret(), true
		}
		vals, err := d.values(ns, ref, secret)
		if err != nil {
			return nil, nil, err
		}
		src := filepath.Join(dir, strconv.Itoa(i))
		if err := os.MkdirAll(src, 0o755); err != nil {
			return nil, nil, err
		}
		for k, v := range vals {
			// Unchanged files are not rewritten: applications may watch them.
			f := filepath.Join(src, k)
			if old, err := os.ReadFile(f); err == nil && bytes.Equal(old, v) {
				continue
			}
			if err := os.WriteFile(f, v, 0o644); err != nil {
				return nil, nil, err
			}
		}
		if ref.GetKey() != "" {
			src = filepath.Join(src, ref.GetKey())
		}
		// Config and Secret mounts are always read-only.
		mounts = append(mounts, runtime.Mount{Source: src, Target: m.GetPath(), ReadOnly: true})
	}
	return env, mounts, nil
}
