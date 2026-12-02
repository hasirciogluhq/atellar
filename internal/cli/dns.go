package cli

import (
	"github.com/spf13/cobra"

	"github.com/hasirciogluhq/atellar/internal/dns"
	"github.com/hasirciogluhq/atellar/internal/network/datapath"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

func (e *env) dnsCmd() *cobra.Command {
	cmd := &cobra.Command{Use: "dns", Short: "Run the node DNS server"}
	cmd.AddCommand(e.dnsRunCmd())
	return cmd
}

func (e *env) dnsRunCmd() *cobra.Command {
	cfg := dns.Config{PinDir: datapath.PinDir}
	cmd := &cobra.Command{
		Use:   "run",
		Short: "Run the DNS server (the dns system DaemonSet runs this)",
		Long: `Run the namespace-aware DNS server on 169.254.1.53 and fd00:a7e1::53.
Names in the cluster domain resolve in the asking container's namespace;
other names go to the node's resolvers. The Manager sets the
ATELLAR_MANAGER, ATELLAR_TOKEN, ATELLAR_CA, ATELLAR_NODE and
ATELLAR_BACKBONE_IP environment of the system DaemonSet's containers.`,
		Args: cobra.NoArgs,
		RunE: func(*cobra.Command, []string) error {
			w, err := stream.WorkloadFromEnv()
			if err != nil {
				return err
			}
			ctx, cancel := signalContext()
			defer cancel()
			return dns.Run(ctx, cfg, w, logger())
		},
	}
	cmd.Flags().StringVar(&cfg.Domain, "domain", envDefault("ATELLAR_DNS_DOMAIN", "atellar.internal"), "cluster DNS domain (ATELLAR_DNS_DOMAIN)")
	return cmd
}
