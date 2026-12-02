package cli

import (
	"encoding/base64"
	"errors"
	"fmt"
	"net/netip"
	"os"

	"github.com/spf13/cobra"
	"github.com/spf13/pflag"

	"github.com/hasirciogluhq/atellar/internal/host"
	"github.com/hasirciogluhq/atellar/internal/hub"
	"github.com/hasirciogluhq/atellar/internal/store/postgres"
)

func (e *env) hubCmd() *cobra.Command {
	cmd := &cobra.Command{Use: "hub", Short: "Run and install the Hub"}
	cmd.AddCommand(e.hubRunCmd(), e.hubInstallCmd())
	return cmd
}

// hubFlags are the flags of hub run and hub install.
type hubFlags struct {
	cfg                             hub.Config
	dbURL, secretKeys, sans, acmeCA string
	pools                           map[*netip.Prefix]*string
}

func newHubFlags(f *pflag.FlagSet) *hubFlags {
	h := &hubFlags{cfg: hub.DefaultConfig(), pools: map[*netip.Prefix]*string{}}
	envFlag(f, &h.cfg.Listen, "listen", h.cfg.Listen, "listen address")
	envFlag(f, &h.cfg.Advertise, "advertise", "", "host:port other Hubs sharing the database reach this one at; required for several Hubs, which also need the same admin token and secret keys")
	envFlag(f, &h.dbURL, "database-url", "", "PostgreSQL URL")
	envFlag(f, &h.cfg.AdminToken, "admin-token", "", "bootstrap admin token")
	envFlag(f, &h.secretKeys, "secret-key", "", "secret encryption keys, base64, comma-separated")
	envFlag(f, &h.sans, "san", "", "extra certificate names or IPs, comma-separated")
	envFlag(f, &h.cfg.SystemImage, "system-image", h.cfg.SystemImage, "image of the DNS and ingress DaemonSets")
	envFlag(f, &h.cfg.ACMEDirectory, "acme-directory", "", "ACME directory of the ingress certificates; empty means Let's Encrypt")
	envFlag(f, &h.cfg.ACMEEmail, "acme-email", "", "contact email of the ACME account")
	envFlag(f, &h.acmeCA, "acme-ca", "", "PEM file of the ACME server's CA when it is not publicly trusted")
	for _, pool := range []struct {
		name, usage string
		p           *netip.Prefix
	}{
		{"default-pool-v4", "IPv4 addresses of containers in Default namespaces", &h.cfg.DefaultPool4},
		{"default-pool-v6", "IPv6 addresses of containers in Default namespaces", &h.cfg.DefaultPool6},
		{"service-pool-v4", "IPv4 Service addresses in Default namespaces", &h.cfg.ServicePool4},
		{"service-pool-v6", "IPv6 Service addresses in Default namespaces", &h.cfg.ServicePool6},
		{"backbone-pool", "node backbone addresses (IPv4, one /32 per node)", &h.cfg.BackbonePool},
	} {
		h.pools[pool.p] = new(string)
		envFlag(f, h.pools[pool.p], pool.name, pool.p.String(), pool.usage)
	}
	return h
}

// config validates the flags and completes cfg.
func (h *hubFlags) config() error {
	if h.dbURL == "" {
		return errors.New("--database-url is required")
	}
	for _, k := range splitList(h.secretKeys) {
		b, err := base64.StdEncoding.DecodeString(k)
		if err != nil {
			return fmt.Errorf("secret key: %w", err)
		}
		h.cfg.SecretKeys = append(h.cfg.SecretKeys, b)
	}
	for p, v := range h.pools {
		var err error
		if *p, err = netip.ParsePrefix(*v); err != nil {
			return fmt.Errorf("address pool: %w", err)
		}
	}
	h.cfg.SANs = splitList(h.sans)
	if h.acmeCA != "" {
		var err error
		if h.cfg.ACMECA, err = os.ReadFile(h.acmeCA); err != nil {
			return err
		}
	}
	return nil
}

const hubKeysHelp = `The secret key encrypts Secrets and the CA key: 32 bytes, base64. Pass a
comma-separated list to rotate keys; the first encrypts, the others only
decrypt, and values under older keys are re-encrypted on start.`

func (e *env) hubRunCmd() *cobra.Command {
	cmd := &cobra.Command{
		Use:   "run",
		Short: "Run the Hub process (the service manager runs this)",
		Long: `Run the Hub. Every flag can also be set from the environment variable
shown in its help text.

` + hubKeysHelp,
		Args: cobra.NoArgs,
	}
	h := newHubFlags(cmd.Flags())
	cmd.RunE = func(cmd *cobra.Command, _ []string) error {
		if err := h.config(); err != nil {
			return err
		}
		ctx, cancel := signalContext()
		defer cancel()
		s, err := postgres.Open(ctx, h.dbURL)
		if err != nil {
			return err
		}
		defer s.Close()
		hb, err := hub.New(ctx, h.cfg, s, logger())
		if err != nil {
			return err
		}
		return hb.Run(ctx)
	}
	return cmd
}

func (e *env) hubInstallCmd() *cobra.Command {
	return e.installCmd(
		host.Service{Name: "atellar-hub", Description: "Atellar Hub", Args: []string{"hub", "run"}},
		`Install the Hub as the service atellar-hub (systemd or OpenRC) and start it.
The flags are those of "hub run"; the ones set on the command line or in
the environment are saved to /etc/atellar/hub.env (mode 0600, it holds
the admin token, the secret key and the database URL), which the service
reads on start. Run it again to change them. The service starts after
PostgreSQL when the database URL points at this host.

`+hubKeysHelp,
		"next: atellar login --hub <this host>:7440 --token <admin token> --ca-cert-hash <ca=sha256:... from \"journalctl -u atellar-hub\" or /var/log/atellar/atellar-hub.log>",
		func(f *pflag.FlagSet) func() ([]string, error) {
			h := newHubFlags(f)
			return func() ([]string, error) {
				if err := h.config(); err != nil {
					return nil, err
				}
				return localPostgres(h.dbURL)
			}
		})
}
