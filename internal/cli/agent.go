package cli

import (
	"errors"
	"fmt"
	"os"

	"github.com/spf13/cobra"
	"github.com/spf13/pflag"

	"github.com/hasirciogluhq/atellar/internal/agent"
	"github.com/hasirciogluhq/atellar/internal/host"
)

func (e *env) agentCmd() *cobra.Command {
	cmd := &cobra.Command{Use: "agent", Short: "Join, install and run a node's agent"}
	cmd.AddCommand(e.agentJoinCmd(), e.agentInstallCmd(), e.agentRunCmd())
	return cmd
}

func (e *env) agentJoinCmd() *cobra.Command {
	var managers, labels []string
	var token, caHash, name, creds string
	cmd := &cobra.Command{
		Use:   "join",
		Short: "Register this node with its cluster's Manager and save its credentials",
		Long: `Register this node using a node join token
(atellar join-tokens create --cluster <name>). The Manager is trusted
through the CA hash printed with the token. Repeat --manager for every
Manager replica; the agent follows the leader among them. Then run
"agent install" to start the agent as a service.`,
		Args: cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			if len(managers) == 0 || token == "" || caHash == "" {
				return errors.New("--manager, --token and --ca-cert-hash are required")
			}
			if name == "" {
				var err error
				if name, err = os.Hostname(); err != nil {
					return err
				}
			}
			l, err := parseMap(labels)
			if err != nil {
				return err
			}
			c, err := agent.Join(cmd.Context(), managers, token, caHash, name, l)
			if err != nil {
				return err
			}
			if err := c.Save(e.host.Path(creds)); err != nil {
				return err
			}
			_, err = fmt.Fprintf(e.out, "node %s joined cluster %s; credentials in %s\nnext: atellar agent install\n", c.Node, c.Cluster, creds)
			return err
		},
	}
	f := cmd.Flags()
	f.StringSliceVar(&managers, "manager", nil, "Manager address (host:port), repeatable")
	f.StringVar(&token, "token", "", "node join token")
	f.StringVar(&caHash, "ca-cert-hash", "", "CA hash (sha256:...)")
	f.StringVar(&name, "name", "", "node name (default: the hostname)")
	f.StringSliceVar(&labels, "label", nil, "node label KEY=VALUE, repeatable (atellar.io/relay=true, atellar.io/ingress=true)")
	f.StringVar(&creds, "credentials", agent.DefaultConfig().CredentialsPath, "where to save the credentials")
	return cmd
}

// newAgentFlags registers the flags of agent run and agent install.
func newAgentFlags(f *pflag.FlagSet) *agent.Config {
	cfg := agent.DefaultConfig()
	envFlag(f, &cfg.CredentialsPath, "credentials", cfg.CredentialsPath, "credentials file from \"agent join\"")
	envFlag(f, &cfg.Containerd, "containerd", cfg.Containerd, "containerd socket")
	envFlag(f, &cfg.DNSDomain, "dns-domain", cfg.DNSDomain, "cluster DNS domain, the containers' search path")
	return &cfg
}

func (e *env) agentRunCmd() *cobra.Command {
	cmd := &cobra.Command{
		Use:   "run",
		Short: "Run the node agent (the service manager runs this)",
		Long: `Run the agent. It needs root, containerd, cgroup v2 and a mounted bpffs.
Containers keep running when it stops or restarts. Every flag can also be
set from the environment variable in its help.`,
		Args: cobra.NoArgs,
	}
	cfg := newAgentFlags(cmd.Flags())
	cmd.RunE = func(cmd *cobra.Command, _ []string) error {
		ctx, cancel := signalContext()
		defer cancel()
		cfg.CredentialsPath = e.host.Path(cfg.CredentialsPath)
		a, err := agent.New(*cfg, logger())
		if err != nil {
			return err
		}
		return a.Run(ctx)
	}
	return cmd
}

func (e *env) agentInstallCmd() *cobra.Command {
	return e.installCmd(
		host.Service{Name: "atellar-agent", Description: "Atellar node agent", Args: []string{"agent", "run"}},
		`Install the agent as the service atellar-agent (systemd or OpenRC), started
after containerd, and start it. Run "agent join" first: the service runs
with the credentials it saved. The flags are those of "agent run"; the
ones set on the command line or in the environment are saved to
/etc/atellar/agent.env (mode 0600), which the service reads on start.
Run it again to change them.`,
		"next: atellar nodes list (on the operator machine) shows this node once it is ready",
		func(f *pflag.FlagSet) func() ([]string, error) {
			cfg := newAgentFlags(f)
			return func() ([]string, error) {
				if err := e.joined(cfg.CredentialsPath, "agent"); err != nil {
					return nil, err
				}
				return []string{"containerd"}, nil
			}
		})
}
