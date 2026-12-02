package cli

import (
	"fmt"

	"connectrpc.com/connect"
	"github.com/spf13/cobra"
	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
)

var containersKind = &kind{
	noun: "containers", singular: "Container", plural: "Containers", namespaced: true,
	service: func(c *client.Client) any { return c.Containers },
	columns: []string{"NAMESPACE", "NAME", "PHASE", "READY", "RESTARTS", "NODE", "IPV4", "AGE"},
	row: func(m proto.Message) []string {
		c := m.(*v1.Container)
		s := c.GetStatus()
		return []string{c.GetMeta().GetNamespace(), c.GetMeta().GetName(), enumName(s.GetPhase()), fmtBool(s.GetReady()), fmtInt(s.GetRestarts()), s.GetNode(), s.GetIpv4(), age(c.GetMeta())}
	},
	verbs: []func(*env, *kind) *cobra.Command{
		func(e *env, k *kind) *cobra.Command {
			var ns, failure string
			var spec specFlags
			cmd := &cobra.Command{
				Use: "create NAME", Short: "Create a standalone container", Args: cobra.ExactArgs(1),
				RunE: func(cmd *cobra.Command, args []string) error {
					t, placement, err := spec.template()
					if err != nil {
						return err
					}
					c := &v1.Container{Meta: &v1.Meta{Name: args[0], Namespace: ns, Labels: t.GetLabels()}, Spec: t.GetSpec(), Placement: placement}
					if failure != "" {
						if c.FailurePolicy, err = parseEnum[v1.FailurePolicy](failure); err != nil {
							return err
						}
					}
					return e.create(cmd.Context(), k, &v1.CreateContainerRequest{Container: c})
				},
			}
			k.scope(cmd, &ns)
			spec.add(cmd.Flags())
			cmd.Flags().StringVar(&failure, "failure-policy", "", "when its node is lost: reschedule (default) or stay")
			return cmd
		},
		func(e *env, k *kind) *cobra.Command {
			var ns string
			var follow bool
			var tail int32
			cmd := &cobra.Command{
				Use: "logs NAME", Short: "Print a container's output", Args: cobra.ExactArgs(1),
				RunE: func(_ *cobra.Command, args []string) error {
					c, err := e.client()
					if err != nil {
						return err
					}
					ctx, cancel := signalContext()
					defer cancel()
					s, err := c.Containers.Logs(ctx, connect.NewRequest(&v1.LogsRequest{Namespace: ns, Name: args[0], Follow: follow, Tail: tail}))
					if err != nil {
						return err
					}
					for s.Receive() {
						fmt.Fprintln(e.out, s.Msg().GetText())
					}
					if ctx.Err() != nil {
						return nil
					}
					return s.Err()
				},
			}
			k.scope(cmd, &ns)
			cmd.Flags().BoolVarP(&follow, "follow", "f", false, "keep printing new output")
			cmd.Flags().Int32Var(&tail, "tail", 0, "only the last N lines (0 = all kept)")
			return cmd
		},
	},
}
