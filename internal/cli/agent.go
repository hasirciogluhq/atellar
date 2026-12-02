package cli

import (
	"errors"
	"fmt"
	"os"

	"github.com/spf13/cobra"

	"github.com/hasirciogluhq/atellar/internal/agent"
)

func (e *env) agentCmd() *cobra.Command {
	cmd := &cobra.Command{Use: "agent", Short: "Join and run a node's agent"}
	cmd.AddCommand(e.agentJoinCmd(), e.agentRunCmd())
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
Manager replica; the agent follows the leader among them.`,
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
			_, err = fmt.Fprintf(e.out, "node %s joined cluster %s; credentials in %s\n", c.Node, c.Cluster, creds)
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

func (e *env) agentRunCmd() *cobra.Command {
	cfg := agent.DefaultConfig()
	cmd := &cobra.Command{
		Use:   "run",
		Short: "Run the node agent (the service manager runs this)",
		Long: `Run the agent. It needs root, containerd, cgroup v2 and a mounted bpffs.
Containers keep running when it stops or restarts. Every flag can also be
set from the environment variable in its help.`,
		Args: cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			ctx, cancel := signalContext()
			defer cancel()
			cfg.CredentialsPath = e.host.Path(cfg.CredentialsPath)
			a, err := agent.New(cfg, logger())
			if err != nil {
				return err
			}
			return a.Run(ctx)
		},
	}
	f := cmd.Flags()
	f.StringVar(&cfg.CredentialsPath, "credentials", envDefault("ATELLAR_CREDENTIALS", cfg.CredentialsPath), "credentials file from `agent join` (ATELLAR_CREDENTIALS)")
	f.StringVar(&cfg.Containerd, "containerd", envDefault("ATELLAR_CONTAINERD", cfg.Containerd), "containerd socket (ATELLAR_CONTAINERD)")
	f.StringVar(&cfg.DNSDomain, "dns-domain", envDefault("ATELLAR_DNS_DOMAIN", cfg.DNSDomain), "cluster DNS domain, the containers' search path (ATELLAR_DNS_DOMAIN)")
	return cmd
}
