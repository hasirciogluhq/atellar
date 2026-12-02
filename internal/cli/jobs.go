package cli

import (
	"github.com/spf13/cobra"
	"github.com/spf13/pflag"
	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
)

var jobsKind = &kind{
	noun: "jobs", singular: "Job", plural: "Jobs", namespaced: true,
	service: func(c *client.Client) any { return c.Jobs },
	columns: []string{"NAMESPACE", "NAME", "PHASE", "SUCCEEDED", "ACTIVE", "FAILED", "CLUSTER", "AGE"},
	row: func(m proto.Message) []string {
		j := m.(*v1.Job)
		s := j.GetStatus()
		return []string{j.GetMeta().GetNamespace(), j.GetMeta().GetName(), enumName(s.GetPhase()),
			fmtInt(s.GetSucceeded()) + "/" + fmtInt(max(j.GetSpec().GetCompletions(), 1)), fmtInt(s.GetActive()), fmtInt(s.GetFailed()), s.GetCluster(), age(j.GetMeta())}
	},
	verbs: []func(*env, *kind) *cobra.Command{func(e *env, k *kind) *cobra.Command {
		var ns string
		var job jobFlags
		cmd := &cobra.Command{
			Use: "create NAME", Short: "Run containers to completion", Args: cobra.ExactArgs(1),
			RunE: func(cmd *cobra.Command, args []string) error {
				spec, err := job.spec()
				if err != nil {
					return err
				}
				return e.create(cmd.Context(), k, &v1.CreateJobRequest{Job: &v1.Job{Meta: &v1.Meta{Name: args[0], Namespace: ns}, Spec: spec}})
			},
		}
		k.scope(cmd, &ns)
		job.add(cmd.Flags())
		return cmd
	}},
}

// jobFlags are shared by jobs and cronjobs.
type jobFlags struct {
	specFlags
	completions, parallelism, backoff int32
}

func (j *jobFlags) add(f *pflag.FlagSet) {
	j.specFlags.add(f)
	f.Int32Var(&j.completions, "completions", 1, "successful containers needed")
	f.Int32Var(&j.parallelism, "parallelism", 1, "containers running at once")
	f.Int32Var(&j.backoff, "backoff-limit", 6, "failures before the job fails")
}

func (j *jobFlags) spec() (*v1.JobSpec, error) {
	t, placement, err := j.template()
	if err != nil {
		return nil, err
	}
	return &v1.JobSpec{Template: t, Placement: placement, Completions: j.completions, Parallelism: j.parallelism, BackoffLimit: j.backoff}, nil
}
