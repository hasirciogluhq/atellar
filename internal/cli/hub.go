package cli

import (
	"encoding/base64"
	"errors"
	"fmt"
	"net/netip"

	"github.com/spf13/cobra"

	"github.com/hasirciogluhq/atellar/internal/hub"
	"github.com/hasirciogluhq/atellar/internal/store/postgres"
)

func (e *env) hubCmd() *cobra.Command {
	cmd := &cobra.Command{Use: "hub", Short: "Run the Hub"}
	cmd.AddCommand(e.hubRunCmd())
	return cmd
}

func (e *env) hubRunCmd() *cobra.Command {
	cfg := hub.DefaultConfig()
	var dbURL, secretKeys, sans string
	pools := map[string]*netip.Prefix{
		"default-pool-v4": &cfg.DefaultPool4, "default-pool-v6": &cfg.DefaultPool6,
		"service-pool-v4": &cfg.ServicePool4, "service-pool-v6": &cfg.ServicePool6,
		"backbone-pool": &cfg.BackbonePool,
	}
	poolFlags := map[string]*string{}
	cmd := &cobra.Command{
		Use:   "run",
		Short: "Run the Hub process (systemd runs this)",
		Long: `Run the Hub. Every flag can also be set from the environment variable
shown in its help text.

The secret key encrypts Secrets and the CA key: 32 bytes, base64. Pass a
comma-separated list to rotate keys; the first encrypts, the others only
decrypt, and values under older keys are re-encrypted on start.`,
		Args: cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			if dbURL == "" {
				return errors.New("--database-url is required")
			}
			for _, k := range splitList(secretKeys) {
				b, err := base64.StdEncoding.DecodeString(k)
				if err != nil {
					return fmt.Errorf("secret key: %w", err)
				}
				cfg.SecretKeys = append(cfg.SecretKeys, b)
			}
			for name, v := range poolFlags {
				if *v == "" {
					continue
				}
				p, err := netip.ParsePrefix(*v)
				if err != nil {
					return fmt.Errorf("--%s: %w", name, err)
				}
				*pools[name] = p
			}
			cfg.SANs = splitList(sans)
			ctx, cancel := signalContext()
			defer cancel()
			s, err := postgres.Open(ctx, dbURL)
			if err != nil {
				return err
			}
			defer s.Close()
			h, err := hub.New(ctx, cfg, s, logger())
			if err != nil {
				return err
			}
			return h.Run(ctx)
		},
	}
	f := cmd.Flags()
	f.StringVar(&cfg.Listen, "listen", envDefault("ATELLAR_LISTEN", cfg.Listen), "listen address (ATELLAR_LISTEN)")
	f.StringVar(&dbURL, "database-url", envDefault("ATELLAR_DATABASE_URL", ""), "PostgreSQL URL (ATELLAR_DATABASE_URL)")
	f.StringVar(&cfg.AdminToken, "admin-token", envDefault("ATELLAR_ADMIN_TOKEN", ""), "bootstrap admin token (ATELLAR_ADMIN_TOKEN)")
	f.StringVar(&secretKeys, "secret-key", envDefault("ATELLAR_SECRET_KEY", ""), "secret encryption keys, base64, comma-separated (ATELLAR_SECRET_KEY)")
	f.StringVar(&sans, "san", envDefault("ATELLAR_SAN", ""), "extra certificate names or IPs, comma-separated (ATELLAR_SAN)")
	f.StringVar(&cfg.SystemImage, "system-image", envDefault("ATELLAR_SYSTEM_IMAGE", cfg.SystemImage), "image of the DNS and ingress DaemonSets (ATELLAR_SYSTEM_IMAGE)")
	for name, p := range pools {
		v := new(string)
		poolFlags[name] = v
		f.StringVar(v, name, "", fmt.Sprintf("address pool (default %s)", p))
	}
	return cmd
}
