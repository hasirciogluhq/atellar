package hub

import (
	"context"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/cron"
	"github.com/hasirciogluhq/atellar/internal/store"
)

func (h *Hub) cronJobs() kindAPI[v1.CronJob, *v1.CronJob, v1.CreateCronJobRequest, v1.ListCronJobsResponse, v1.CronJobEvent] {
	return kindAPI[v1.CronJob, *v1.CronJob, v1.CreateCronJobRequest, v1.ListCronJobsResponse, v1.CronJobEvent]{
		kind: store.CronJobs, service: "CronJobService", singular: "CronJob", plural: "CronJobs",
		fromCreate: func(r *v1.CreateCronJobRequest) (*v1.CronJob, string) { return r.GetCronJob(), r.GetRequestId() },
		list:       func(items []*v1.CronJob) *v1.ListCronJobsResponse { return &v1.ListCronJobsResponse{Items: items} },
		event:      func(t v1.EventType, o *v1.CronJob) *v1.CronJobEvent { return &v1.CronJobEvent{Type: t, Object: o} },
		prepare: func(ctx context.Context, c *v1.CronJob) error {
			if err := validateCronJob(c); err != nil {
				return err
			}
			cluster, err := h.place(ctx, c.GetJob().GetPlacement())
			if err != nil {
				return err
			}
			c.Status = &v1.CronJobStatus{Cluster: cluster}
			return nil
		},
		update: func(_ context.Context, old, req *v1.CronJob) (*v1.CronJob, error) {
			req.Status = old.Status
			return req, validateCronJob(req)
		},
	}
}

func validateCronJob(c *v1.CronJob) error {
	if _, err := cron.Parse(c.GetSchedule()); err != nil {
		return invalid("%v", err)
	}
	if c.ConcurrencyPolicy == v1.ConcurrencyPolicy_CONCURRENCY_POLICY_UNSPECIFIED {
		c.ConcurrencyPolicy = v1.ConcurrencyPolicy_CONCURRENCY_POLICY_ALLOW
	}
	if c.Job == nil {
		return invalid("job is required")
	}
	return validateJobSpec(c.GetMeta().GetNamespace(), c.Job)
}
