package cli

import (
	"github.com/spf13/cobra"
	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
)

var cronJobsKind = &kind{
	noun: "cronjobs", singular: "CronJob", plural: "CronJobs", namespaced: true,
	service: func(c *client.Client) any { return c.CronJobs },
	columns: []string{"NAMESPACE", "NAME", "SCHEDULE", "SUSPENDED", "ACTIVE", "LAST", "AGE"},
	row: func(m proto.Message) []string {
		c := m.(*v1.CronJob)
		last := ""
		if t := c.GetStatus().GetLastScheduleTime(); t != nil {
			last = t.AsTime().Format("2006-01-02 15:04")
		}
		return []string{c.GetMeta().GetNamespace(), c.GetMeta().GetName(), c.GetSchedule(), fmtBool(c.GetSuspend()), fmtInt(int32(len(c.GetStatus().GetActiveJobs()))), last, age(c.GetMeta())}
	},
	verbs: []func(*env, *kind) *cobra.Command{
		func(e *env, k *kind) *cobra.Command {
			var ns, schedule, concurrency string
			var job jobFlags
			cmd := &cobra.Command{
				Use: "create NAME", Short: "Create jobs on a cron schedule", Args: cobra.ExactArgs(1),
				RunE: func(cmd *cobra.Command, args []string) error {
					spec, err := job.spec()
					if err != nil {
						return err
					}
					cp, err := parseEnum[v1.ConcurrencyPolicy](concurrency)
					if err != nil {
						return err
					}
					return e.create(cmd.Context(), k, &v1.CreateCronJobRequest{CronJob: &v1.CronJob{
						Meta: &v1.Meta{Name: args[0], Namespace: ns}, Schedule: schedule, ConcurrencyPolicy: cp, Job: spec,
					}})
				},
			}
			k.scope(cmd, &ns)
			job.add(cmd.Flags())
			cmd.Flags().StringVar(&schedule, "schedule", "", `cron schedule, e.g. "*/5 * * * *"`)
			cmd.Flags().StringVar(&concurrency, "concurrency", "allow", "allow, forbid or replace overlapping runs")
			return cmd
		},
		func(e *env, k *kind) *cobra.Command { return suspendCmd(e, k, "suspend", "Stop creating jobs", true) },
		func(e *env, k *kind) *cobra.Command {
			return suspendCmd(e, k, "resume", "Create jobs on schedule again", false)
		},
	},
}

func suspendCmd(e *env, k *kind, use, short string, suspend bool) *cobra.Command {
	var ns string
	cmd := &cobra.Command{
		Use: use + " NAME", Short: short, Args: cobra.ExactArgs(1),
		RunE: func(cmd *cobra.Command, args []string) error {
			return update(e, cmd.Context(), k, ns, args[0], func(c *v1.CronJob) error {
				c.Suspend = suspend
				return nil
			})
		},
	}
	k.scope(cmd, &ns)
	return cmd
}
