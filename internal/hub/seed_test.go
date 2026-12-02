package hub

import (
	"context"
	"testing"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// TestSeed restarts the Hub's seeding on a stored state: the system
// DaemonSets come back to their built-in form exactly once, with the ACME
// settings, and keep their status.
func TestSeed(t *testing.T) {
	th := newTestHub(t)
	ctx := context.Background()
	h := th.h
	h.cfg.ACMEDirectory, h.cfg.ACMECA = "https://pebble:14000/dir", []byte("PEM")

	ds, err := th.store.Get(ctx, store.DaemonSets, auth.SystemNamespace, "ingress")
	if err != nil {
		t.Fatal(err)
	}
	withStatus := ds.(*v1.DaemonSet)
	withStatus.Status = &v1.DaemonSetStatus{Desired: 2}
	withStatus.Template.Spec.Command = []string{"changed"}
	if _, err := th.store.Update(ctx, store.DaemonSets, withStatus); err != nil {
		t.Fatal(err)
	}
	for range 2 {
		if err := h.seed(ctx); err != nil {
			t.Fatal(err)
		}
	}

	got, err := th.store.Get(ctx, store.DaemonSets, auth.SystemNamespace, "ingress")
	if err != nil {
		t.Fatal(err)
	}
	d := got.(*v1.DaemonSet)
	spec := d.GetTemplate().GetSpec()
	if c := spec.GetCommand(); len(c) != 3 || c[1] != "ingress" {
		t.Fatalf("command = %v", c)
	}
	if len(spec.GetEnv()) != 2 || spec.GetEnv()[0].GetName() != "ATELLAR_ACME_CA" || len(spec.GetMounts()) != 1 {
		t.Fatalf("env = %v, mounts = %v", spec.GetEnv(), spec.GetMounts())
	}
	if d.GetStatus().GetDesired() != 2 || d.GetMeta().GetId() != withStatus.GetMeta().GetId() {
		t.Fatalf("status or identity lost: %v", d)
	}
	ca, err := th.store.Get(ctx, store.Configs, auth.SystemNamespace, acmeCAConfig)
	if err != nil || ca.(*v1.Config).GetData()["ca.pem"] != "PEM" {
		t.Fatalf("acme-ca config = %v, %v", ca, err)
	}
}
