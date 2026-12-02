package cli

import (
	"errors"
	"fmt"

	"github.com/spf13/cobra"

	"github.com/hasirciogluhq/atellar/internal/manager"
	"github.com/hasirciogluhq/atellar/internal/store"
	"github.com/hasirciogluhq/atellar/internal/store/memory"
	"github.com/hasirciogluhq/atellar/internal/store/postgres"
)

const defaultManagerCredentials = "/etc/atellar/manager.json"

func (e *env) managerCmd() *cobra.Command {
	cmd := &cobra.Command{Use: "manager", Short: "Join and run a cluster's Manager"}
	cmd.AddCommand(e.managerJoinCmd(), e.managerRunCmd())
	return cmd
}

func (e *env) managerJoinCmd() *cobra.Command {
	var hub, token, caHash, creds string
	cmd := &cobra.Command{
		Use:   "join",
		Short: "Register this Manager with the Hub and save its credentials",
		Long: `Register this Manager with the Hub using a manager join token
(atellar join-tokens create --kind manager --cluster <name>). The Hub is
trusted through the CA hash printed with the token. The credentials file
is the Manager's configuration; copy it to every replica of the cluster.`,
		Args: cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			if hub == "" || token == "" || caHash == "" {
				return errors.New("--hub, --token and --ca-cert-hash are required")
			}
			c, err := manager.Join(cmd.Context(), hub, token, caHash)
			if err != nil {
				return err
			}
			if err := c.Save(e.host.Path(creds)); err != nil {
				return err
			}
			_, err = fmt.Fprintf(e.out, "joined cluster %s; credentials in %s\n", c.Cluster, creds)
			return err
		},
	}
	f := cmd.Flags()
	f.StringVar(&hub, "hub", "", "Hub address (host:port)")
	f.StringVar(&token, "token", "", "manager join token")
	f.StringVar(&caHash, "ca-cert-hash", "", "Hub CA hash (sha256:...)")
	f.StringVar(&creds, "credentials", defaultManagerCredentials, "where to save the credentials")
	return cmd
}

func (e *env) managerRunCmd() *cobra.Command {
	cfg := manager.Config{}
	var dbURL string
	cmd := &cobra.Command{
		Use:   "run",
		Short: "Run the Manager process (the service manager runs this)",
		Long: `Run the Manager. Without a database it keeps state in memory and must be
the only replica; it rebuilds the cluster from agent reports on restart.
With PostgreSQL several replicas share the store and elect a leader.
Every flag can also be set from the environment variable in its help.`,
		Args: cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			if cfg.Advertise == "" {
				return errors.New("--advertise is required: the address nodes reach this Manager on")
			}
			ctx, cancel := signalContext()
			defer cancel()
			var s store.Store = memory.New()
			if dbURL != "" {
				pg, err := postgres.Open(ctx, dbURL)
				if err != nil {
					return err
				}
				s = pg
			}
			defer s.Close()
			cfg.CredentialsPath = e.host.Path(cfg.CredentialsPath)
			m, err := manager.New(cfg, s, logger())
			if err != nil {
				return err
			}
			return m.Run(ctx)
		},
	}
	f := cmd.Flags()
	f.StringVar(&cfg.Listen, "listen", envDefault("ATELLAR_LISTEN", ":7441"), "listen address (ATELLAR_LISTEN)")
	f.StringVar(&cfg.Advertise, "advertise", envDefault("ATELLAR_ADVERTISE", ""), "host:port nodes reach this replica on (ATELLAR_ADVERTISE)")
	f.StringVar(&cfg.CredentialsPath, "credentials", envDefault("ATELLAR_CREDENTIALS", defaultManagerCredentials), "credentials file from `manager join` (ATELLAR_CREDENTIALS)")
	f.StringVar(&dbURL, "database-url", envDefault("ATELLAR_DATABASE_URL", ""), "PostgreSQL URL; empty keeps state in memory (ATELLAR_DATABASE_URL)")
	return cmd
}
