package cli

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"

	"github.com/spf13/cobra"
	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
)

var configsKind = &kind{
	noun: "configs", singular: "Config", plural: "Configs", namespaced: true,
	service: func(c *client.Client) any { return c.Configs },
	columns: []string{"NAMESPACE", "NAME", "KEYS", "AGE"},
	row: func(m proto.Message) []string {
		c := m.(*v1.Config)
		return []string{c.GetMeta().GetNamespace(), c.GetMeta().GetName(), fmtInt(int32(len(c.GetData()))), age(c.GetMeta())}
	},
	verbs: []func(*env, *kind) *cobra.Command{func(e *env, k *kind) *cobra.Command {
		var ns string
		var d dataFlags
		cmd := &cobra.Command{
			Use: "create NAME", Short: "Create a config (plain key/value data)", Args: cobra.ExactArgs(1),
			RunE: func(cmd *cobra.Command, args []string) error {
				data, err := d.read()
				if err != nil {
					return err
				}
				c := &v1.Config{Meta: &v1.Meta{Name: args[0], Namespace: ns}, Data: map[string]string{}}
				for key, v := range data {
					c.Data[key] = string(v)
				}
				return e.create(cmd.Context(), k, &v1.CreateConfigRequest{Config: c})
			},
		}
		k.scope(cmd, &ns)
		d.add(cmd)
		return cmd
	}},
}

// dataFlags read Config and Secret data from the command line and files.
type dataFlags struct{ literals, files []string }

func (d *dataFlags) add(cmd *cobra.Command) {
	cmd.Flags().StringArrayVar(&d.literals, "from-literal", nil, "KEY=VALUE (repeatable)")
	cmd.Flags().StringArrayVar(&d.files, "from-file", nil, "[KEY=]PATH, the key defaults to the file name (repeatable)")
}

func (d *dataFlags) read() (map[string][]byte, error) {
	out := map[string][]byte{}
	for _, kv := range d.literals {
		key, v, ok := strings.Cut(kv, "=")
		if !ok {
			return nil, fmt.Errorf("--from-literal %q: want KEY=VALUE", kv)
		}
		out[key] = []byte(v)
	}
	for _, kv := range d.files {
		key, path, ok := strings.Cut(kv, "=")
		if !ok {
			key, path = filepath.Base(kv), kv
		}
		b, err := os.ReadFile(path)
		if err != nil {
			return nil, err
		}
		out[key] = b
	}
	return out, nil
}
