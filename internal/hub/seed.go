package hub

import (
	"context"
	"errors"
	"maps"
	"slices"

	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// seed creates the built-in roles, the system namespace and the system
// DaemonSets, and brings existing ones back to their built-in form.
func (h *Hub) seed(ctx context.Context) error {
	for _, name := range slices.Sorted(maps.Keys(auth.BuiltinRoles)) {
		role := &v1.Role{Meta: &v1.Meta{Name: name}, Scopes: auth.BuiltinRoles[name], Builtin: true}
		if err := h.ensure(ctx, store.Roles, role); err != nil {
			return err
		}
	}
	if _, err := h.store.Get(ctx, store.Namespaces, "", auth.SystemNamespace); errors.Is(err, store.ErrNotFound) {
		id, err := h.store.Next(ctx, "namespace_id")
		if err != nil {
			return err
		}
		ns := &v1.Namespace{
			Meta:           &v1.Meta{Name: auth.SystemNamespace},
			NetworkType:    v1.NetworkType_NETWORK_TYPE_DEFAULT,
			NamespaceId:    uint32(id),
			InternetEgress: true,
		}
		if _, err := h.store.Create(ctx, store.Namespaces, ns, ""); err != nil && !errors.Is(err, store.ErrExists) {
			return err
		}
	} else if err != nil {
		return err
	}
	for _, ds := range h.systemDaemonSets() {
		if err := h.ensure(ctx, store.DaemonSets, ds); err != nil {
			return err
		}
	}
	return nil
}

// ensure creates obj or resets the stored copy to it, keeping status fields
// that are not set in obj.
func (h *Hub) ensure(ctx context.Context, k *store.Kind, obj store.Object) error {
	m := obj.GetMeta()
	old, err := h.store.Get(ctx, k, m.GetNamespace(), m.GetName())
	if errors.Is(err, store.ErrNotFound) {
		_, err = h.store.Create(ctx, k, obj, "")
		if errors.Is(err, store.ErrExists) {
			return nil
		}
		return err
	}
	if err != nil {
		return err
	}
	merged := proto.Clone(old).(store.Object)
	proto.Merge(merged, obj)
	if proto.Equal(merged, old) {
		return nil
	}
	merged.GetMeta().ResourceVersion = 0
	_, err = h.store.Update(ctx, k, merged)
	return err
}

func (h *Hub) systemDaemonSets() []*v1.DaemonSet {
	spec := func(role string, mounts ...*v1.Mount) *v1.ContainerSpec {
		return &v1.ContainerSpec{
			Image:         h.cfg.SystemImage,
			Command:       []string{"atellar", role, "run"},
			HostNetwork:   true,
			Privileged:    true,
			RestartPolicy: v1.RestartPolicy_RESTART_POLICY_ALWAYS,
			Mounts:        mounts,
			Resources:     &v1.Resources{CpuRequestMillis: 50, MemoryRequestBytes: 32 << 20},
		}
	}
	bpf := &v1.Mount{Path: "/sys/fs/bpf", Source: &v1.Mount_HostPath{HostPath: "/sys/fs/bpf"}, ReadOnly: true}
	return []*v1.DaemonSet{
		{
			Meta:     &v1.Meta{Name: "dns", Namespace: auth.SystemNamespace, Labels: map[string]string{"atellar.io/system": "dns"}},
			Template: &v1.Template{Labels: map[string]string{"atellar.io/system": "dns"}, Spec: spec("dns", bpf)},
		},
		{
			Meta:      &v1.Meta{Name: "ingress", Namespace: auth.SystemNamespace, Labels: map[string]string{"atellar.io/system": "ingress"}},
			Template:  &v1.Template{Labels: map[string]string{"atellar.io/system": "ingress"}, Spec: spec("ingress")},
			Placement: &v1.Placement{NodeSelector: map[string]string{"atellar.io/ingress": "true"}},
		},
	}
}
