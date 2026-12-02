package controller

import (
	"time"

	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

const defaultBackoffLimit = 6

// Job runs containers until `completions` succeeded, at most `parallelism`
// at a time; more than `backoff_limit` failures fail the Job. Containers
// never restart in place, so every failure is one counted attempt.
func Job(j *v1.Job, owned []*v1.Container, now time.Time) (Result, *v1.JobStatus) {
	var res Result
	spec := j.GetSpec()
	completions, parallelism, backoff := max(spec.GetCompletions(), 1), max(spec.GetParallelism(), 1), spec.GetBackoffLimit()
	if backoff == 0 {
		backoff = defaultBackoffLimit
	}
	st := &v1.JobStatus{Phase: v1.JobPhase_JOB_PHASE_RUNNING, StartTime: j.GetStatus().GetStartTime(), CompletionTime: j.GetStatus().GetCompletionTime()}
	if st.StartTime == nil {
		st.StartTime = timestamppb.New(now)
	}
	var active []*v1.Container
	for _, c := range owned {
		switch c.GetStatus().GetPhase() {
		case v1.ContainerPhase_CONTAINER_PHASE_SUCCEEDED:
			st.Succeeded++
		case v1.ContainerPhase_CONTAINER_PHASE_FAILED:
			st.Failed++
		default:
			active = append(active, c)
		}
	}
	st.Active = int32(len(active))
	switch {
	case st.Succeeded >= completions:
		st.Phase = v1.JobPhase_JOB_PHASE_SUCCEEDED
	case st.Failed > backoff:
		st.Phase = v1.JobPhase_JOB_PHASE_FAILED
	}
	if st.Phase != v1.JobPhase_JOB_PHASE_RUNNING {
		res.Delete = active
		if st.CompletionTime == nil {
			st.CompletionTime = timestamppb.New(now)
		}
		return res, st
	}
	for range min(parallelism-st.Active, completions-st.Succeeded-st.Active) {
		c := fromTemplate(j.GetMeta().GetNamespace(), Owner("job", j.GetMeta().GetName()), spec.GetTemplate(), spec.GetPlacement())
		c.Spec.RestartPolicy = v1.RestartPolicy_RESTART_POLICY_NO
		res.Create = append(res.Create, c)
	}
	return res, st
}
