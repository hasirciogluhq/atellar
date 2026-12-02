package hub

import (
	"context"
	"errors"
	"maps"
	"slices"
	"strings"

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
	if len(h.cfg.ACMECA) > 0 {
		ca := &v1.Config{Meta: &v1.Meta{Name: acmeCAConfig, Namespace: auth.SystemNamespace}, Data: map[string]string{"ca.pem": string(h.cfg.ACMECA)}}
		if err := h.ensure(ctx, store.Configs, ca); err != nil {
			return err
		}
	}
	for _, ds := range h.systemDaemonSets() {
		if err := h.ensure(ctx, store.DaemonSets, ds); err != nil {
			return err
		}
	}
	return nil
}

// acmeCAConfig holds the ACME server's CA for the ingress.
const acmeCAConfig = "acme-ca"

// ensure creates obj or resets the stored copy to it, keeping the stored
// meta (identity, times) apart from labels, and the stored status.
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
	next := proto.Clone(obj).(store.Object)
	meta := proto.Clone(old.GetMeta()).(*v1.Meta)
	meta.Labels = m.GetLabels()
	proto.Reset(next.GetMeta())
	proto.Merge(next.GetMeta(), meta)
	r := next.ProtoReflect()
	if f := r.Descriptor().Fields().ByName("status"); f != nil && !r.Has(f) && old.ProtoReflect().Has(f) {
		r.Set(f, old.ProtoReflect().Get(f))
	}
	if proto.Equal(next, old) {
		return nil
	}
	next.GetMeta().ResourceVersion = 0
	_, err = h.store.Update(ctx, k, next)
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
	ingress := spec("ingress")
	for name, v := range map[string]string{"ATELLAR_ACME_DIRECTORY": h.cfg.ACMEDirectory, "ATELLAR_ACME_EMAIL": h.cfg.ACMEEmail} {
		if v != "" {
			ingress.Env = append(ingress.Env, &v1.EnvVar{Name: name, Source: &v1.EnvVar_Value{Value: v}})
		}
	}
	if len(h.cfg.ACMECA) > 0 {
		const path = "/etc/atellar/acme-ca.pem"
		ingress.Env = append(ingress.Env, &v1.EnvVar{Name: "ATELLAR_ACME_CA", Source: &v1.EnvVar_Value{Value: path}})
		ingress.Mounts = append(ingress.Mounts, &v1.Mount{Path: path, Source: &v1.Mount_Config{Config: &v1.KeyRef{Name: acmeCAConfig, Key: "ca.pem"}}})
	}
	slices.SortFunc(ingress.Env, func(a, b *v1.EnvVar) int { return strings.Compare(a.GetName(), b.GetName()) })
	return []*v1.DaemonSet{
		{
			Meta:     &v1.Meta{Name: "dns", Namespace: auth.SystemNamespace, Labels: map[string]string{"atellar.io/system": "dns"}},
			Template: &v1.Template{Labels: map[string]string{"atellar.io/system": "dns"}, Spec: spec("dns", bpf)},
		},
		{
			Meta:      &v1.Meta{Name: "ingress", Namespace: auth.SystemNamespace, Labels: map[string]string{"atellar.io/system": "ingress"}},
			Template:  &v1.Template{Labels: map[string]string{"atellar.io/system": "ingress"}, Spec: ingress},
			Placement: &v1.Placement{NodeSelector: map[string]string{"atellar.io/ingress": "true"}},
		},
	}
}
