// Package controller turns workloads into containers (pure). Each function
// gets one workload and the containers it owns and returns what to create
// and delete plus the workload's status; the Manager names, schedules,
// addresses and stores the result.
package controller

import (
	"slices"
	"strings"

	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

// Result is what a pass wants changed.
type Result struct {
	// Create holds containers without a name; DaemonSet containers come
	// with their node set.
	Create []*v1.Container
	Delete []*v1.Container
}

// Owner is the owner reference a workload stamps on its containers.
func Owner(kind, name string) string { return kind + "/" + name }

// OwnerName splits an owner reference.
func OwnerName(owner string) (kind, name string) {
	kind, name, _ = strings.Cut(owner, "/")
	return kind, name
}

func fromTemplate(namespace, owner string, t *v1.Template, p *v1.Placement) *v1.Container {
	return &v1.Container{
		Meta:          &v1.Meta{Namespace: namespace, Labels: t.GetLabels()},
		Spec:          proto.Clone(t.GetSpec()).(*v1.ContainerSpec),
		Placement:     p,
		FailurePolicy: v1.FailurePolicy_FAILURE_POLICY_RESCHEDULE,
		Owner:         owner,
	}
}

func ready(c *v1.Container) bool { return c.GetStatus().GetReady() }

// victims orders containers for deletion: not ready first, then newest name.
func victims(cs []*v1.Container) []*v1.Container {
	out := slices.Clone(cs)
	slices.SortFunc(out, func(a, b *v1.Container) int {
		if ready(a) != ready(b) {
			if ready(a) {
				return 1
			}
			return -1
		}
		return strings.Compare(b.GetMeta().GetName(), a.GetMeta().GetName())
	})
	return out
}

func count(cs []*v1.Container, f func(*v1.Container) bool) int {
	n := 0
	for _, c := range cs {
		if f(c) {
			n++
		}
	}
	return n
}
