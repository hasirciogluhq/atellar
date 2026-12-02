package cli

import (
	"os"

	"github.com/spf13/cobra"
	"golang.org/x/crypto/acme"

	"github.com/hasirciogluhq/atellar/internal/ingress"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

func (e *env) ingressCmd() *cobra.Command {
	cmd := &cobra.Command{Use: "ingress", Short: "Run the edge proxy"}
	cmd.AddCommand(e.ingressRunCmd())
	return cmd
}

func (e *env) ingressRunCmd() *cobra.Command {
	var cfg ingress.Config
	var caFile string
	cmd := &cobra.Command{
		Use:   "run",
		Short: "Run the edge proxy (the ingress system DaemonSet runs this)",
		Long: `Run the edge proxy: HTTPS for every HTTP Ingress with certificates from
ACME (HTTP-01 or TLS-ALPN-01), HTTP to HTTPS redirects, and a listener for
every TCP Ingress. Requests reach backends in any cluster through origin
tunnels to their nodes. The Manager sets the
ATELLAR_MANAGER, ATELLAR_TOKEN, ATELLAR_CA, ATELLAR_NODE and
ATELLAR_BACKBONE_IP environment of the system DaemonSet's containers.`,
		Args: cobra.NoArgs,
		RunE: func(*cobra.Command, []string) error {
			w, err := stream.WorkloadFromEnv()
			if err != nil {
				return err
			}
			if caFile != "" {
				if cfg.ACMECA, err = os.ReadFile(caFile); err != nil {
					return err
				}
			}
			ctx, cancel := signalContext()
			defer cancel()
			return ingress.Run(ctx, cfg, w, logger())
		},
	}
	f := cmd.Flags()
	f.StringVar(&cfg.HTTP, "http", envDefault("ATELLAR_INGRESS_HTTP", ":80"), "HTTP listen address: ACME HTTP-01 and redirects (ATELLAR_INGRESS_HTTP)")
	f.StringVar(&cfg.HTTPS, "https", envDefault("ATELLAR_INGRESS_HTTPS", ":443"), "HTTPS listen address (ATELLAR_INGRESS_HTTPS)")
	f.StringVar(&cfg.ACMEDirectory, "acme-directory", envDefault("ATELLAR_ACME_DIRECTORY", acme.LetsEncryptURL), "ACME directory URL (ATELLAR_ACME_DIRECTORY)")
	f.StringVar(&cfg.ACMEEmail, "acme-email", envDefault("ATELLAR_ACME_EMAIL", ""), "contact email of the ACME account (ATELLAR_ACME_EMAIL)")
	f.StringVar(&caFile, "acme-ca", envDefault("ATELLAR_ACME_CA", ""), "PEM file of the CA to trust for the ACME server instead of the system roots (ATELLAR_ACME_CA)")
	return cmd
}
