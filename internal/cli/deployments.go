package cli

import (
	"github.com/spf13/cobra"
	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
)

var deploymentsKind = &kind{
	noun: "deployments", singular: "Deployment", plural: "Deployments", namespaced: true,
	service: func(c *client.Client) any { return c.Deployments },
	columns: []string{"NAMESPACE", "NAME", "READY", "UPDATED", "REVISION", "CLUSTER", "IMAGE", "AGE"},
	row: func(m proto.Message) []string {
		d := m.(*v1.Deployment)
		s := d.GetStatus()
		return []string{d.GetMeta().GetNamespace(), d.GetMeta().GetName(), fmtInt(s.GetReadyReplicas()) + "/" + fmtInt(d.GetReplicas()),
			fmtInt(s.GetUpdatedReplicas()), fmtInt(s.GetRevision()), s.GetCluster(), d.GetTemplate().GetSpec().GetImage(), age(d.GetMeta())}
	},
	verbs: []func(*env, *kind) *cobra.Command{
		func(e *env, k *kind) *cobra.Command {
			var ns string
			var spec specFlags
			var replicas, surge, unavailable int32
			cmd := &cobra.Command{
				Use: "create NAME", Short: "Create a deployment", Args: cobra.ExactArgs(1),
				RunE: func(cmd *cobra.Command, args []string) error {
					t, placement, err := spec.template()
					if err != nil {
						return err
					}
					return e.create(cmd.Context(), k, &v1.CreateDeploymentRequest{Deployment: &v1.Deployment{
						Meta: &v1.Meta{Name: args[0], Namespace: ns}, Template: t, Placement: placement,
						Replicas: replicas, MaxSurge: surge, MaxUnavailable: unavailable,
					}})
				},
			}
			k.scope(cmd, &ns)
			spec.add(cmd.Flags())
			cmd.Flags().Int32Var(&replicas, "replicas", 1, "number of containers")
			cmd.Flags().Int32Var(&surge, "max-surge", 1, "extra containers allowed during a rolling update")
			cmd.Flags().Int32Var(&unavailable, "max-unavailable", 0, "containers allowed to be unready during a rolling update")
			return cmd
		},
		func(e *env, k *kind) *cobra.Command {
			var ns string
			cmd := &cobra.Command{
				Use: "scale NAME REPLICAS", Short: "Change the number of containers", Args: cobra.ExactArgs(2),
				RunE: func(cmd *cobra.Command, args []string) error {
					n, err := parseInt32(args[1])
					if err != nil {
						return err
					}
					return update(e, cmd.Context(), k, ns, args[0], func(d *v1.Deployment) error {
						d.Replicas = n
						return nil
					})
				},
			}
			k.scope(cmd, &ns)
			return cmd
		},
		func(e *env, k *kind) *cobra.Command {
			var ns string
			cmd := &cobra.Command{
				Use: "set-image NAME IMAGE", Short: "Roll out a new image", Args: cobra.ExactArgs(2),
				RunE: func(cmd *cobra.Command, args []string) error {
					return update(e, cmd.Context(), k, ns, args[0], func(d *v1.Deployment) error {
						d.Template.Spec.Image = args[1]
						return nil
					})
				},
			}
			k.scope(cmd, &ns)
			return cmd
		},
		func(e *env, k *kind) *cobra.Command {
			var ns string
			var revision int64
			cmd := &cobra.Command{
				Use: "rollback NAME", Short: "Roll back to an earlier revision (default: the previous one)", Args: cobra.ExactArgs(1),
				RunE: func(cmd *cobra.Command, args []string) error {
					res, err := k.call(e, cmd.Context(), "RollbackDeployment", &v1.RollbackDeploymentRequest{Namespace: ns, Name: args[0], Revision: revision})
					if err != nil {
						return err
					}
					return e.print(k, res)
				},
			}
			k.scope(cmd, &ns)
			cmd.Flags().Int64Var(&revision, "revision", 0, "revision to roll back to")
			return cmd
		},
	},
}
