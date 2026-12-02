package cli

import (
	"strings"

	"github.com/spf13/cobra"
	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
)

var daemonSetsKind = &kind{
	noun: "daemonsets", singular: "DaemonSet", plural: "DaemonSets", namespaced: true,
	service: func(c *client.Client) any { return c.DaemonSets },
	columns: []string{"NAMESPACE", "NAME", "READY", "CLUSTERS", "IMAGE", "AGE"},
	row: func(m proto.Message) []string {
		d := m.(*v1.DaemonSet)
		s := d.GetStatus()
		return []string{d.GetMeta().GetNamespace(), d.GetMeta().GetName(), fmtInt(s.GetReady()) + "/" + fmtInt(s.GetDesired()),
			strings.Join(s.GetClusters(), ","), d.GetTemplate().GetSpec().GetImage(), age(d.GetMeta())}
	},
	verbs: []func(*env, *kind) *cobra.Command{func(e *env, k *kind) *cobra.Command {
		var ns string
		var spec specFlags
		cmd := &cobra.Command{
			Use: "create NAME", Short: "Run one container on every matching node", Args: cobra.ExactArgs(1),
			RunE: func(cmd *cobra.Command, args []string) error {
				t, placement, err := spec.template()
				if err != nil {
					return err
				}
				return e.create(cmd.Context(), k, &v1.CreateDaemonSetRequest{DaemonSet: &v1.DaemonSet{
					Meta: &v1.Meta{Name: args[0], Namespace: ns}, Template: t, Placement: placement,
				}})
			},
		}
		k.scope(cmd, &ns)
		spec.add(cmd.Flags())
		return cmd
	}},
}
