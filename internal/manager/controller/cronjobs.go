package controller

import (
	"fmt"
	"slices"
	"strings"
	"time"

	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/cron"
)

// keepFinished is how many finished Jobs of a CronJob stay for inspection.
const keepFinished = 3

// CronJob starts a Job at each schedule time. Missed runs collapse into
// one run for the latest missed time. Job names derive from the schedule
// time, so a repeated pass never starts the same run twice.
func CronJob(cj *v1.CronJob, jobs []*v1.Job, now time.Time) (create, del []*v1.Job, st *v1.CronJobStatus, err error) {
	sched, err := cron.Parse(cj.GetSchedule())
	if err != nil {
		return nil, nil, nil, err
	}
	st = &v1.CronJobStatus{LastScheduleTime: cj.GetStatus().GetLastScheduleTime()}
	last := cj.GetMeta().GetCreateTime().AsTime()
	if st.LastScheduleTime != nil {
		last = st.LastScheduleTime.AsTime()
	}
	var active, finished []*v1.Job
	for _, j := range jobs {
		if p := j.GetStatus().GetPhase(); p == v1.JobPhase_JOB_PHASE_SUCCEEDED || p == v1.JobPhase_JOB_PHASE_FAILED {
			finished = append(finished, j)
		} else {
			active = append(active, j)
		}
	}
	if due := latest(sched, last, now); !due.IsZero() && !cj.GetSuspend() {
		st.LastScheduleTime = timestamppb.New(due)
		switch {
		case cj.GetConcurrencyPolicy() == v1.ConcurrencyPolicy_CONCURRENCY_POLICY_FORBID && len(active) > 0:
		default:
			if cj.GetConcurrencyPolicy() == v1.ConcurrencyPolicy_CONCURRENCY_POLICY_REPLACE {
				del, active = active, nil
			}
			j := &v1.Job{
				Meta:  &v1.Meta{Name: fmt.Sprintf("%s-%d", cj.GetMeta().GetName(), due.Unix()/60), Namespace: cj.GetMeta().GetNamespace()},
				Spec:  proto.Clone(cj.GetJob()).(*v1.JobSpec),
				Owner: Owner("cronjob", cj.GetMeta().GetName()),
			}
			create = append(create, j)
			active = append(active, j)
		}
	}
	slices.SortFunc(finished, func(a, b *v1.Job) int { return strings.Compare(b.GetMeta().GetName(), a.GetMeta().GetName()) })
	if len(finished) > keepFinished {
		del = append(del, finished[keepFinished:]...)
	}
	for _, j := range active {
		st.ActiveJobs = append(st.ActiveJobs, j.GetMeta().GetName())
	}
	slices.Sort(st.ActiveJobs)
	return create, del, st, nil
}

// latest returns the last schedule time in (last, now], or zero.
func latest(s *cron.Schedule, last, now time.Time) time.Time {
	var due time.Time
	for t := s.Next(last); !t.After(now); t = s.Next(t) {
		due = t
	}
	return due
}
