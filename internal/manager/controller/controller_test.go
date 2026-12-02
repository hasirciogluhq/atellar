package controller

import (
	"fmt"
	"testing"
	"time"

	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

func ctr(name, rev string, ready bool, phase v1.ContainerPhase) *v1.Container {
	return &v1.Container{
		Meta:     &v1.Meta{Name: name},
		Revision: rev,
		Spec:     &v1.ContainerSpec{Image: "img:" + rev},
		Status:   &v1.ContainerStatus{Ready: ready, Phase: phase},
	}
}

func names(cs []*v1.Container) string {
	s := ""
	for _, c := range cs {
		s += c.GetMeta().GetName() + ","
	}
	return s
}

func TestDeployment(t *testing.T) {
	running := v1.ContainerPhase_CONTAINER_PHASE_RUNNING
	dep := func(replicas, surge, unavail int32) *v1.Deployment {
		return &v1.Deployment{
			Meta: &v1.Meta{Name: "web", Namespace: "ns"}, Replicas: replicas, MaxSurge: surge, MaxUnavailable: unavail,
			Template: &v1.Template{Spec: &v1.ContainerSpec{Image: "img:b"}},
			History:  []*v1.DeploymentRevision{{Revision: 1, Hash: "a"}, {Revision: 2, Hash: "b"}},
		}
	}
	tests := []struct {
		name       string
		d          *v1.Deployment
		owned      []*v1.Container
		wantCreate int
		wantDelete string
	}{
		{"scale up from zero", dep(3, 1, 0), nil, 3, ""},
		{"steady", dep(2, 1, 0), []*v1.Container{ctr("x", "b", true, running), ctr("y", "b", true, running)}, 0, ""},
		{"scale down not ready first", dep(1, 1, 0), []*v1.Container{ctr("x", "b", true, running), ctr("y", "b", false, running)}, 0, "y,"},
		{"rollout surges one", dep(2, 1, 0), []*v1.Container{ctr("x", "a", true, running), ctr("y", "a", true, running)}, 1, ""},
		{"rollout waits for readiness", dep(2, 1, 0), []*v1.Container{ctr("x", "a", true, running), ctr("y", "a", true, running), ctr("n1", "b", false, running)}, 0, ""},
		{"rollout removes one old when new is ready", dep(2, 1, 0), []*v1.Container{ctr("x", "a", true, running), ctr("y", "a", true, running), ctr("n1", "b", true, running)}, 0, "y,"},
		{"max unavailable deletes without surge", dep(2, 0, 1), []*v1.Container{ctr("x", "a", true, running), ctr("y", "a", true, running)}, 0, "y,"},
		{"unready old goes at once", dep(2, 1, 0), []*v1.Container{ctr("x", "a", false, running), ctr("y", "a", true, running)}, 1, "x,"},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			res, st := Deployment(tt.d, tt.owned)
			if len(res.Create) != tt.wantCreate || names(res.Delete) != tt.wantDelete {
				t.Fatalf("create %d delete %q, want %d %q", len(res.Create), names(res.Delete), tt.wantCreate, tt.wantDelete)
			}
			for _, c := range res.Create {
				if c.GetRevision() != "b" || c.GetOwner() != "deployment/web" || c.GetMeta().GetNamespace() != "ns" {
					t.Fatalf("created %v", c)
				}
			}
			if int(st.GetReplicas()) != len(tt.owned) {
				t.Fatalf("status %v", st)
			}
		})
	}
}

func TestDaemonSet(t *testing.T) {
	node := func(name string, state v1.NodeState, labels map[string]string) *v1.Node {
		return &v1.Node{Meta: &v1.Meta{Name: name, Labels: labels}, Status: &v1.NodeStatus{State: state}}
	}
	ready, lost := v1.NodeState_NODE_STATE_READY, v1.NodeState_NODE_STATE_LOST
	edge := map[string]string{"edge": "true"}
	ds := &v1.DaemonSet{
		Meta:      &v1.Meta{Name: "dns", Namespace: "sys"},
		Template:  &v1.Template{Spec: &v1.ContainerSpec{Image: "img:b"}},
		Placement: &v1.Placement{NodeSelector: edge},
	}
	on := func(name, node, rev string, ok bool) *v1.Container {
		c := ctr(name, "", ok, v1.ContainerPhase_CONTAINER_PHASE_RUNNING)
		c.Spec.Image, c.Status.Node = "img:"+rev, node
		return c
	}
	tests := []struct {
		name       string
		nodes      []*v1.Node
		owned      []*v1.Container
		wantCreate string
		wantDelete string
		desired    int32
	}{
		{"creates on matching nodes", []*v1.Node{node("a", ready, edge), node("b", ready, nil)}, nil, "a,", "", 1},
		{"keeps lost node container", []*v1.Node{node("a", lost, edge)}, []*v1.Container{on("x", "a", "b", false)}, "", "", 0},
		{"removes from unmatched node", []*v1.Node{node("a", ready, nil)}, []*v1.Container{on("x", "a", "b", true)}, "", "x,", 0},
		{"dedups per node", []*v1.Node{node("a", ready, edge)}, []*v1.Container{on("x", "a", "b", true), on("y", "a", "b", false)}, "", "y,", 1},
		{"replaces one outdated when all ready", []*v1.Node{node("a", ready, edge), node("b", ready, edge)},
			[]*v1.Container{on("x", "a", "a", true), on("y", "b", "a", true)}, "", "y,", 2},
		{"waits while one is unavailable", []*v1.Node{node("a", ready, edge), node("b", ready, edge)},
			[]*v1.Container{on("x", "a", "a", true), on("y", "b", "b", false)}, "", "", 2},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			res, st := DaemonSet(ds, tt.nodes, tt.owned)
			created := ""
			for _, c := range res.Create {
				created += c.GetStatus().GetNode() + ","
			}
			if created != tt.wantCreate || names(res.Delete) != tt.wantDelete || st.GetDesired() != tt.desired {
				t.Fatalf("create %q delete %q desired %d, want %q %q %d", created, names(res.Delete), st.GetDesired(), tt.wantCreate, tt.wantDelete, tt.desired)
			}
		})
	}
}

func TestJob(t *testing.T) {
	now := time.Unix(1000, 0)
	job := &v1.Job{Meta: &v1.Meta{Name: "j"}, Spec: &v1.JobSpec{Completions: 3, Parallelism: 2, BackoffLimit: 1, Template: &v1.Template{Spec: &v1.ContainerSpec{}}}}
	ok, bad, run := v1.ContainerPhase_CONTAINER_PHASE_SUCCEEDED, v1.ContainerPhase_CONTAINER_PHASE_FAILED, v1.ContainerPhase_CONTAINER_PHASE_RUNNING
	tests := []struct {
		name       string
		owned      []*v1.Container
		wantCreate int
		wantDelete int
		phase      v1.JobPhase
	}{
		{"starts parallelism", nil, 2, 0, v1.JobPhase_JOB_PHASE_RUNNING},
		{"tops up", []*v1.Container{ctr("a", "", false, ok), ctr("b", "", false, run)}, 1, 0, v1.JobPhase_JOB_PHASE_RUNNING},
		{"last completion", []*v1.Container{ctr("a", "", false, ok), ctr("b", "", false, ok), ctr("c", "", false, run)}, 0, 0, v1.JobPhase_JOB_PHASE_RUNNING},
		{"succeeds", []*v1.Container{ctr("a", "", false, ok), ctr("b", "", false, ok), ctr("c", "", false, ok)}, 0, 0, v1.JobPhase_JOB_PHASE_SUCCEEDED},
		{"fails past backoff and stops active", []*v1.Container{ctr("a", "", false, bad), ctr("b", "", false, bad), ctr("c", "", false, run)}, 0, 1, v1.JobPhase_JOB_PHASE_FAILED},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			res, st := Job(job, tt.owned, now)
			if len(res.Create) != tt.wantCreate || len(res.Delete) != tt.wantDelete || st.GetPhase() != tt.phase {
				t.Fatalf("create %d delete %d phase %v", len(res.Create), len(res.Delete), st.GetPhase())
			}
			for _, c := range res.Create {
				if c.GetSpec().GetRestartPolicy() != v1.RestartPolicy_RESTART_POLICY_NO {
					t.Fatal("job containers must not restart in place")
				}
			}
			if st.GetPhase() != v1.JobPhase_JOB_PHASE_RUNNING && st.GetCompletionTime() == nil {
				t.Fatal("finished job without completion time")
			}
		})
	}
}

func TestCronJob(t *testing.T) {
	created := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)
	cron := func(policy v1.ConcurrencyPolicy, last time.Time) *v1.CronJob {
		cj := &v1.CronJob{
			Meta: &v1.Meta{Name: "c", CreateTime: timestamppb.New(created)}, Schedule: "*/10 * * * *",
			ConcurrencyPolicy: policy, Job: &v1.JobSpec{},
		}
		if !last.IsZero() {
			cj.Status = &v1.CronJobStatus{LastScheduleTime: timestamppb.New(last)}
		}
		return cj
	}
	job := func(name string, phase v1.JobPhase) *v1.Job {
		return &v1.Job{Meta: &v1.Meta{Name: name}, Status: &v1.JobStatus{Phase: phase}}
	}
	running, done := v1.JobPhase_JOB_PHASE_RUNNING, v1.JobPhase_JOB_PHASE_SUCCEEDED
	at := func(m int) time.Time { return created.Add(time.Duration(m) * time.Minute) }
	tests := []struct {
		name       string
		cj         *v1.CronJob
		jobs       []*v1.Job
		now        time.Time
		wantCreate string
		wantDelete string
	}{
		{"not due", cron(v1.ConcurrencyPolicy_CONCURRENCY_POLICY_ALLOW, time.Time{}), nil, at(5), "", ""},
		{"due", cron(v1.ConcurrencyPolicy_CONCURRENCY_POLICY_ALLOW, time.Time{}), nil, at(12), fmt.Sprintf("c-%d,", at(10).Unix()/60), ""},
		{"missed runs collapse", cron(v1.ConcurrencyPolicy_CONCURRENCY_POLICY_ALLOW, time.Time{}), nil, at(35), fmt.Sprintf("c-%d,", at(30).Unix()/60), ""},
		{"already ran", cron(v1.ConcurrencyPolicy_CONCURRENCY_POLICY_ALLOW, at(10)), nil, at(12), "", ""},
		{"forbid skips", cron(v1.ConcurrencyPolicy_CONCURRENCY_POLICY_FORBID, time.Time{}), []*v1.Job{job("old", running)}, at(12), "", ""},
		{"replace stops active", cron(v1.ConcurrencyPolicy_CONCURRENCY_POLICY_REPLACE, time.Time{}), []*v1.Job{job("old", running)}, at(12), fmt.Sprintf("c-%d,", at(10).Unix()/60), "old,"},
		{"prunes finished", cron(v1.ConcurrencyPolicy_CONCURRENCY_POLICY_ALLOW, at(10)),
			[]*v1.Job{job("c-1", done), job("c-2", done), job("c-3", done), job("c-4", done)}, at(12), "", "c-1,"},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			create, del, st, err := CronJob(tt.cj, tt.jobs, tt.now)
			if err != nil {
				t.Fatal(err)
			}
			jn := func(js []*v1.Job) string {
				s := ""
				for _, j := range js {
					s += j.GetMeta().GetName() + ","
				}
				return s
			}
			if jn(create) != tt.wantCreate || jn(del) != tt.wantDelete {
				t.Fatalf("create %q delete %q, want %q %q", jn(create), jn(del), tt.wantCreate, tt.wantDelete)
			}
			if len(create) > 0 && (create[0].GetOwner() != "cronjob/c" || len(st.GetActiveJobs()) == 0) {
				t.Fatalf("job %v status %v", create[0], st)
			}
		})
	}
}

func TestNodeState(t *testing.T) {
	now := time.Unix(10000, 0)
	ago := func(d time.Duration) time.Time { return now.Add(-d) }
	tests := []struct {
		name            string
		heartbeat, peer time.Time
		want            v1.NodeState
	}{
		{"fresh heartbeat", ago(5 * time.Second), time.Time{}, v1.NodeState_NODE_STATE_READY},
		{"missed heartbeats", ago(time.Minute), time.Time{}, v1.NodeState_NODE_STATE_NOT_READY},
		{"peers still reach it", ago(time.Hour), ago(time.Minute), v1.NodeState_NODE_STATE_NOT_READY},
		{"lost", ago(6 * time.Minute), ago(6 * time.Minute), v1.NodeState_NODE_STATE_LOST},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			if got := NodeState(tt.heartbeat, tt.peer, now); got != tt.want {
				t.Fatalf("got %v, want %v", got, tt.want)
			}
		})
	}
}
