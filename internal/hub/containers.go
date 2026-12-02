package hub

import (
	"context"

	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/store"
)

func (h *Hub) containers() kindAPI[v1.Container, *v1.Container, v1.CreateContainerRequest, v1.ListContainersResponse, v1.ContainerEvent] {
	return kindAPI[v1.Container, *v1.Container, v1.CreateContainerRequest, v1.ListContainersResponse, v1.ContainerEvent]{
		kind: store.Containers, service: "ContainerService", singular: "Container", plural: "Containers",
		fromCreate: func(r *v1.CreateContainerRequest) (*v1.Container, string) { return r.GetContainer(), r.GetRequestId() },
		list: func(items []*v1.Container) *v1.ListContainersResponse {
			return &v1.ListContainersResponse{Items: items}
		},
		event: func(t v1.EventType, o *v1.Container) *v1.ContainerEvent {
			return &v1.ContainerEvent{Type: t, Object: o}
		},
		prepare: func(ctx context.Context, c *v1.Container) error {
			if err := validateSpec(c.GetMeta().GetNamespace(), c.GetSpec()); err != nil {
				return err
			}
			if c.FailurePolicy == v1.FailurePolicy_FAILURE_POLICY_UNSPECIFIED {
				c.FailurePolicy = v1.FailurePolicy_FAILURE_POLICY_RESCHEDULE
			}
			cluster, err := h.place(ctx, c.GetPlacement())
			if err != nil {
				return err
			}
			c.Owner, c.Revision = "", ""
			c.Status = &v1.ContainerStatus{Phase: v1.ContainerPhase_CONTAINER_PHASE_PENDING, Cluster: cluster}
			return nil
		},
		// A changed spec makes the Manager recreate the container in place.
		update: func(_ context.Context, old, req *v1.Container) (*v1.Container, error) {
			if old.GetOwner() != "" && !proto.Equal(old.GetSpec(), req.GetSpec()) {
				return nil, invalid("container %s is managed by %s; change the workload instead", old.GetMeta().GetName(), old.GetOwner())
			}
			if err := validateSpec(old.GetMeta().GetNamespace(), req.GetSpec()); err != nil {
				return nil, err
			}
			req.Owner, req.Revision, req.Status, req.Placement, req.FailurePolicy = old.Owner, old.Revision, old.Status, old.Placement, old.FailurePolicy
			return req, nil
		},
		// Deleting a workload's container makes its Manager replace it.
		remove: func(ctx context.Context, c *v1.Container) error {
			if c.GetOwner() != "" {
				h.deliver(ctx, c.GetStatus().GetCluster(), &v1.HubUpdate{Msg: &v1.HubUpdate_DeleteContainer{
					DeleteContainer: &v1.ContainerGone{Namespace: c.GetMeta().GetNamespace(), Name: c.GetMeta().GetName()},
				}})
			}
			return nil
		},
	}
}

// validateSpec checks a container spec; host access is only allowed in the
// system namespace.
func validateSpec(namespace string, s *v1.ContainerSpec) error {
	if s.GetImage() == "" {
		return invalid("image is required")
	}
	system := namespace == auth.SystemNamespace
	if (s.GetHostNetwork() || s.GetPrivileged()) && !system {
		return invalid("host network and privileged containers are only allowed in %s", auth.SystemNamespace)
	}
	for _, m := range s.GetMounts() {
		if m.GetPath() == "" || m.GetPath()[0] != '/' {
			return invalid("mount path %q must be absolute", m.GetPath())
		}
		if m.GetHostPath() != "" && !system {
			return invalid("hostPath mounts are only allowed in %s", auth.SystemNamespace)
		}
	}
	for _, p := range []*v1.Probe{s.GetStartupProbe(), s.GetLivenessProbe(), s.GetReadinessProbe()} {
		if p == nil {
			continue
		}
		port := p.GetHttp().GetPort() + p.GetTcp().GetPort()
		if (p.GetHttp() != nil || p.GetTcp() != nil) && (port <= 0 || port > 65535) {
			return invalid("probe port %d out of range", port)
		}
		if p.GetExec() != nil && len(p.GetExec().GetCommand()) == 0 {
			return invalid("exec probe needs a command")
		}
	}
	r := s.GetResources()
	if r.GetCpuLimitMillis() != 0 && r.GetCpuLimitMillis() < r.GetCpuRequestMillis() ||
		r.GetMemoryLimitBytes() != 0 && r.GetMemoryLimitBytes() < r.GetMemoryRequestBytes() {
		return invalid("resource limits must not be below requests")
	}
	if s.GetRestartPolicy() == v1.RestartPolicy_RESTART_POLICY_UNSPECIFIED {
		s.RestartPolicy = v1.RestartPolicy_RESTART_POLICY_ALWAYS
	}
	return nil
}
