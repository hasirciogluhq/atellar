package cli

import (
	"maps"
	"strings"

	"github.com/spf13/cobra"
	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
)

var clustersKind = &kind{
	noun: "clusters", singular: "Cluster", plural: "Clusters",
	service: func(c *client.Client) any { return c.Clusters },
	columns: []string{"NAME", "CONNECTED", "NODES", "READY", "VERSION", "AGE"},
	row: func(m proto.Message) []string {
		c := m.(*v1.Cluster)
		s := c.GetStatus()
		return []string{c.GetMeta().GetName(), fmtBool(s.GetConnected()), fmtInt(s.GetNodes()), fmtInt(s.GetReadyNodes()), s.GetManagerVersion(), age(c.GetMeta())}
	},
	verbs: []func(*env, *kind) *cobra.Command{
		func(e *env, k *kind) *cobra.Command {
			var labels []string
			cmd := &cobra.Command{
				Use: "create NAME", Short: "Create a cluster; its Manager joins with a manager join token", Args: cobra.ExactArgs(1),
				RunE: func(cmd *cobra.Command, args []string) error {
					l, err := parseMap(labels)
					if err != nil {
						return err
					}
					return e.create(cmd.Context(), k, &v1.CreateClusterRequest{Cluster: &v1.Cluster{Meta: &v1.Meta{Name: args[0], Labels: l}}})
				},
			}
			cmd.Flags().StringSliceVar(&labels, "label", nil, "labels k=v used by cluster selectors")
			return cmd
		},
		labelCmd[*v1.Cluster],
	},
}

// labelCmd sets (k=v) and removes (k-) labels of any kind.
func labelCmd[T interface {
	proto.Message
	GetMeta() *v1.Meta
}](e *env, k *kind) *cobra.Command {
	var ns string
	cmd := &cobra.Command{
		Use: "label NAME k=v... k-...", Short: "Set or remove labels", Args: cobra.MinimumNArgs(2),
		RunE: func(cmd *cobra.Command, args []string) error {
			return update(e, cmd.Context(), k, ns, args[0], func(o T) error {
				meta := o.GetMeta()
				if meta.Labels == nil {
					meta.Labels = map[string]string{}
				}
				for _, a := range args[1:] {
					if key, ok := strings.CutSuffix(a, "-"); ok {
						delete(meta.Labels, key)
						continue
					}
					m, err := parseMap([]string{a})
					if err != nil {
						return err
					}
					maps.Copy(meta.Labels, m)
				}
				return nil
			})
		},
	}
	k.scope(cmd, &ns)
	return cmd
}
