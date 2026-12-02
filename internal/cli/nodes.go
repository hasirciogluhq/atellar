package cli

import (
	"strings"

	"github.com/spf13/cobra"
	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
)

var nodesKind = &kind{
	noun: "nodes", singular: "Node", plural: "Nodes",
	service: func(c *client.Client) any { return c.Nodes },
	columns: []string{"NAME", "CLUSTER", "STATE", "BACKBONE", "PUBLIC", "ADDRESSES", "VERSION", "AGE"},
	row: func(m proto.Message) []string {
		n := m.(*v1.Node)
		s := n.GetStatus()
		state := enumName(s.GetState())
		if n.GetUnschedulable() {
			state += ",cordoned"
		}
		return []string{n.GetMeta().GetName(), n.GetCluster(), state, s.GetBackboneIp(), s.GetPublicIp(), strings.Join(s.GetAddresses(), ","), s.GetAgentVersion(), age(n.GetMeta())}
	},
	verbs: []func(*env, *kind) *cobra.Command{
		labelCmd[*v1.Node],
		func(e *env, k *kind) *cobra.Command { return cordonCmd(e, k, "cordon", true) },
		func(e *env, k *kind) *cobra.Command { return cordonCmd(e, k, "uncordon", false) },
	},
}

func cordonCmd(e *env, k *kind, use string, unschedulable bool) *cobra.Command {
	short := "Stop placing new containers on a node"
	if !unschedulable {
		short = "Allow placing containers on a node again"
	}
	return &cobra.Command{
		Use: use + " NAME", Short: short, Args: cobra.ExactArgs(1),
		RunE: func(cmd *cobra.Command, args []string) error {
			return update(e, cmd.Context(), k, "", args[0], func(n *v1.Node) error {
				n.Unschedulable = unschedulable
				return nil
			})
		},
	}
}
