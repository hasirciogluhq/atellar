package cli

import (
	"bytes"
	"fmt"
	"net/netip"
	"os"
	"strings"

	"github.com/jackc/pgx/v5/pgconn"
	"github.com/spf13/cobra"
	"github.com/spf13/pflag"

	"github.com/hasirciogluhq/atellar/internal/host"
)

// envFlag registers a flag of a role's run command. Its default comes from
// the environment variable ATELLAR_<NAME>, which is also how the service
// reads the values that install saved in its env file.
func envFlag(f *pflag.FlagSet, p *string, name, fallback, usage string) {
	env := envName(name)
	f.StringVar(p, name, envDefault(env, fallback), usage+" ("+env+")")
}

func envName(flag string) string {
	return "ATELLAR_" + strings.ToUpper(strings.ReplaceAll(flag, "-", "_"))
}

// installCmd is "<role> install" for the role s runs. flags registers the
// flags of "<role> run" and returns check, which validates them and returns
// the services s must start after.
func (e *env) installCmd(s host.Service, long, next string, flags func(*pflag.FlagSet) (check func() ([]string, error))) *cobra.Command {
	fs := pflag.NewFlagSet(s.Name, pflag.ContinueOnError)
	check := flags(fs)
	cmd := &cobra.Command{
		Use:   "install",
		Short: "Install and start the " + s.Name + " service",
		Long:  long,
		Args:  cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			after, err := check()
			if err != nil {
				return err
			}
			s.EnvFile, s.After = "/etc/atellar/"+s.Args[0]+".env", after
			if err := e.host.WriteFile(s.EnvFile, envFile(fs), 0o600); err != nil {
				return err
			}
			if err := e.host.Install(s); err != nil {
				return err
			}
			_, err = fmt.Fprintf(e.out, "%s installed and started\n%s\n", s.Name, next)
			return err
		},
	}
	cmd.Flags().AddFlagSet(fs)
	return cmd
}

// envQuote escapes a value for double quotes, which systemd's
// EnvironmentFile and a POSIX shell (OpenRC sources the file) read alike.
var envQuote = strings.NewReplacer(`\`, `\\`, `"`, `\"`, "$", `\$`, "`", "\\`")

// envFile renders the flags set on the command line or in the environment
// as KEY="value" lines.
func envFile(fs *pflag.FlagSet) []byte {
	var b bytes.Buffer
	fs.VisitAll(func(f *pflag.Flag) {
		name := envName(f.Name)
		if _, ok := os.LookupEnv(name); ok || f.Changed {
			fmt.Fprintf(&b, "%s=\"%s\"\n", name, envQuote.Replace(f.Value.String()))
		}
	})
	return b.Bytes()
}

// joined fails unless "<role> join" saved the credentials the service needs.
func (e *env) joined(creds, role string) error {
	if _, err := os.Stat(e.host.Path(creds)); err != nil {
		return fmt.Errorf("%w; run \"atellar %s join\" first", err, role)
	}
	return nil
}

// localPostgres returns the PostgreSQL service when the database URL points
// at this host (loopback or a Unix socket), so the role starts after it.
func localPostgres(dbURL string) ([]string, error) {
	if dbURL == "" {
		return nil, nil
	}
	c, err := pgconn.ParseConfig(dbURL)
	if err != nil {
		return nil, err
	}
	a, err := netip.ParseAddr(c.Host)
	if c.Host == "localhost" || strings.HasPrefix(c.Host, "/") || err == nil && a.IsLoopback() {
		return []string{"postgresql"}, nil
	}
	return nil, nil
}
