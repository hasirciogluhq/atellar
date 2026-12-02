package hub

import (
	"context"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
)

func (h *Hub) jobs() kindAPI[v1.Job, *v1.Job, v1.CreateJobRequest, v1.ListJobsResponse, v1.JobEvent] {
	return kindAPI[v1.Job, *v1.Job, v1.CreateJobRequest, v1.ListJobsResponse, v1.JobEvent]{
		kind: store.Jobs, service: "JobService", singular: "Job", plural: "Jobs",
		fromCreate: func(r *v1.CreateJobRequest) (*v1.Job, string) { return r.GetJob(), r.GetRequestId() },
		list:       func(items []*v1.Job) *v1.ListJobsResponse { return &v1.ListJobsResponse{Items: items} },
		event:      func(t v1.EventType, o *v1.Job) *v1.JobEvent { return &v1.JobEvent{Type: t, Object: o} },
		prepare: func(ctx context.Context, j *v1.Job) error {
			if err := validateJobSpec(j.GetMeta().GetNamespace(), j.GetSpec()); err != nil {
				return err
			}
			cluster, err := h.place(ctx, j.GetSpec().GetPlacement())
			if err != nil {
				return err
			}
			j.Owner = ""
			j.Status = &v1.JobStatus{Cluster: cluster, Phase: v1.JobPhase_JOB_PHASE_RUNNING}
			return nil
		},
		// A Job's spec is fixed once it runs.
		update: func(_ context.Context, old, req *v1.Job) (*v1.Job, error) {
			req.Spec, req.Owner, req.Status = old.Spec, old.Owner, old.Status
			return req, nil
		},
	}
}

func validateJobSpec(namespace string, s *v1.JobSpec) error {
	if s.GetCompletions() < 0 || s.GetParallelism() < 0 || s.GetBackoffLimit() < 0 {
		return invalid("completions, parallelism and backoffLimit must not be negative")
	}
	if s.Completions == 0 {
		s.Completions = 1
	}
	if s.Parallelism == 0 {
		s.Parallelism = 1
	}
	if s.BackoffLimit == 0 {
		s.BackoffLimit = 6
	}
	if s.GetTemplate().GetSpec().GetRestartPolicy() == v1.RestartPolicy_RESTART_POLICY_ALWAYS {
		return invalid("job containers cannot use restart policy always")
	}
	if s.GetTemplate().GetSpec() != nil && s.Template.Spec.RestartPolicy == v1.RestartPolicy_RESTART_POLICY_UNSPECIFIED {
		s.Template.Spec.RestartPolicy = v1.RestartPolicy_RESTART_POLICY_NO
	}
	return validateSpec(namespace, s.GetTemplate().GetSpec())
}
