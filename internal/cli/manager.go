package cli

import (
	"errors"
	"fmt"

	"github.com/spf13/cobra"
	"github.com/spf13/pflag"

	"github.com/hasirciogluhq/atellar/internal/host"
	"github.com/hasirciogluhq/atellar/internal/manager"
	"github.com/hasirciogluhq/atellar/internal/store"
	"github.com/hasirciogluhq/atellar/internal/store/memory"
	"github.com/hasirciogluhq/atellar/internal/store/postgres"
)

const defaultManagerCredentials = "/etc/atellar/manager.json"

func (e *env) managerCmd() *cobra.Command {
	cmd := &cobra.Command{Use: "manager", Short: "Join, install and run a cluster's Manager"}
	cmd.AddCommand(e.managerJoinCmd(), e.managerInstallCmd(), e.managerRunCmd())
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
is the Manager's configuration; copy it to every replica of the cluster.
Then run "manager install" to start the Manager as a service.`,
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
			_, err = fmt.Fprintf(e.out, "joined cluster %s; credentials in %s\nnext: atellar manager install --advertise <host:port nodes reach>\n", c.Cluster, creds)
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

// managerFlags are the flags of manager run and manager install.
type managerFlags struct {
	cfg   manager.Config
	dbURL string
}

func newManagerFlags(f *pflag.FlagSet) *managerFlags {
	m := &managerFlags{}
	envFlag(f, &m.cfg.Listen, "listen", ":7441", "listen address")
	envFlag(f, &m.cfg.Advertise, "advertise", "", "host:port nodes reach this replica on")
	envFlag(f, &m.cfg.CredentialsPath, "credentials", defaultManagerCredentials, "credentials file from \"manager join\"")
	envFlag(f, &m.dbURL, "database-url", "", "PostgreSQL URL; empty keeps state in memory")
	return m
}

func (m *managerFlags) check() error {
	if m.cfg.Advertise == "" {
		return errors.New("--advertise is required: the address nodes reach this Manager on")
	}
	return nil
}

func (e *env) managerRunCmd() *cobra.Command {
	cmd := &cobra.Command{
		Use:   "run",
		Short: "Run the Manager process (the service manager runs this)",
		Long: `Run the Manager. Without a database it keeps state in memory and must be
the only replica; it rebuilds the cluster from agent reports on restart.
With PostgreSQL several replicas share the store and elect a leader.
Every flag can also be set from the environment variable in its help.`,
		Args: cobra.NoArgs,
	}
	m := newManagerFlags(cmd.Flags())
	cmd.RunE = func(cmd *cobra.Command, _ []string) error {
		if err := m.check(); err != nil {
			return err
		}
		ctx, cancel := signalContext()
		defer cancel()
		var s store.Store = memory.New()
		if m.dbURL != "" {
			pg, err := postgres.Open(ctx, m.dbURL)
			if err != nil {
				return err
			}
			s = pg
		}
		defer s.Close()
		m.cfg.CredentialsPath = e.host.Path(m.cfg.CredentialsPath)
		mg, err := manager.New(m.cfg, s, logger())
		if err != nil {
			return err
		}
		return mg.Run(ctx)
	}
	return cmd
}

func (e *env) managerInstallCmd() *cobra.Command {
	return e.installCmd(
		host.Service{Name: "atellar-manager", Description: "Atellar Manager", Args: []string{"manager", "run"}},
		`Install the Manager as the service atellar-manager (systemd or OpenRC) and
start it. Run "manager join" first: the service runs with the credentials
it saved. The flags are those of "manager run"; the ones set on the command
line or in the environment are saved to /etc/atellar/manager.env (mode
0600, it may hold the database URL), which the service reads on start.
Run it again to change them. The service starts after PostgreSQL when the
database URL points at this host.`,
		"next: atellar join-tokens create --cluster <cluster>, then atellar agent join and atellar agent install on every node",
		func(f *pflag.FlagSet) func() ([]string, error) {
			m := newManagerFlags(f)
			return func() ([]string, error) {
				if err := m.check(); err != nil {
					return nil, err
				}
				if err := e.joined(m.cfg.CredentialsPath, "manager"); err != nil {
					return nil, err
				}
				return localPostgres(m.dbURL)
			}
		})
}
