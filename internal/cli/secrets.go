package cli

import (
	"github.com/spf13/cobra"
	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
)

var secretsKind = &kind{
	noun: "secrets", singular: "Secret", plural: "Secrets", namespaced: true,
	service: func(c *client.Client) any { return c.Secrets },
	columns: []string{"NAMESPACE", "NAME", "KEYS", "AGE"},
	row: func(m proto.Message) []string {
		s := m.(*v1.Secret)
		return []string{s.GetMeta().GetNamespace(), s.GetMeta().GetName(), fmtInt(int32(len(s.GetData()))), age(s.GetMeta())}
	},
	verbs: []func(*env, *kind) *cobra.Command{func(e *env, k *kind) *cobra.Command {
		var ns string
		var d dataFlags
		cmd := &cobra.Command{
			Use: "create NAME", Short: "Create a secret (encrypted in the Hub, only in memory on nodes)", Args: cobra.ExactArgs(1),
			RunE: func(cmd *cobra.Command, args []string) error {
				data, err := d.read()
				if err != nil {
					return err
				}
				return e.create(cmd.Context(), k, &v1.CreateSecretRequest{Secret: &v1.Secret{Meta: &v1.Meta{Name: args[0], Namespace: ns}, Data: data}})
			},
		}
		k.scope(cmd, &ns)
		d.add(cmd)
		return cmd
	}},
}
