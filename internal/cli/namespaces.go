package cli

import (
	"github.com/spf13/cobra"
	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
)

var namespacesKind = &kind{
	noun: "namespaces", singular: "Namespace", plural: "Namespaces",
	service: func(c *client.Client) any { return c.Namespaces },
	columns: []string{"NAME", "ID", "TYPE", "EGRESS", "RUNTIME", "AGE"},
	row: func(m proto.Message) []string {
		n := m.(*v1.Namespace)
		return []string{n.GetMeta().GetName(), fmtInt(n.GetNamespaceId()), enumName(n.GetNetworkType()), fmtBool(n.GetInternetEgress()), enumName(n.GetRuntimeClass()), age(n.GetMeta())}
	},
	verbs: []func(*env, *kind) *cobra.Command{func(e *env, k *kind) *cobra.Command {
		var typ, runtime string
		var cidrs, serviceCIDRs, labels []string
		var egress bool
		cmd := &cobra.Command{
			Use: "create NAME", Short: "Create a namespace", Args: cobra.ExactArgs(1),
			RunE: func(cmd *cobra.Command, args []string) error {
				ns := &v1.Namespace{Meta: &v1.Meta{Name: args[0]}, Cidrs: cidrs, ServiceCidrs: serviceCIDRs, InternetEgress: egress}
				var err error
				if ns.Meta.Labels, err = parseMap(labels); err != nil {
					return err
				}
				if ns.NetworkType, err = parseEnum[v1.NetworkType](typ); err != nil {
					return err
				}
				if runtime != "" {
					if ns.RuntimeClass, err = parseEnum[v1.RuntimeClass](runtime); err != nil {
						return err
					}
				}
				return e.create(cmd.Context(), k, &v1.CreateNamespaceRequest{Namespace: ns})
			},
		}
		f := cmd.Flags()
		f.StringVar(&typ, "type", "default", "network type: default (shared, policies apply) or private (own routing domain)")
		f.StringSliceVar(&cidrs, "cidr", nil, "Private only, required: one IPv4 and one IPv6 container CIDR")
		f.StringSliceVar(&serviceCIDRs, "service-cidr", nil, "Private only, required: one IPv4 and one IPv6 Service CIDR")
		f.BoolVar(&egress, "egress", true, "allow internet egress")
		f.StringVar(&runtime, "runtime-class", "", "runc or gvisor (default runc)")
		f.StringSliceVar(&labels, "label", nil, "labels k=v")
		return cmd
	}},
}
