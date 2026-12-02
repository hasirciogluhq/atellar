package cli

import (
	"cmp"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"os"
	"path/filepath"
	"slices"
	"time"

	"connectrpc.com/connect"
	"github.com/spf13/cobra"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/pki"
)

// hubContext is one Hub the CLI talks to, with the API key it uses.
type hubContext struct {
	Hub   string `json:"hub"`
	Token string `json:"token"`
	CAPEM string `json:"ca_pem"`
	// Renewed is when Token was saved; an API key is replaced after a third
	// of its lifetime, so a context in use never expires.
	Renewed time.Time `json:"renewed"`
}

// cliConfig is the operator's CLI configuration file.
type cliConfig struct {
	Current  string                 `json:"current"`
	Contexts map[string]*hubContext `json:"contexts"`
}

// configPath is $ATELLAR_CONFIG, or atellar/config.json in the user's
// configuration directory.
func configPath() (string, error) {
	if p := os.Getenv("ATELLAR_CONFIG"); p != "" {
		return p, nil
	}
	dir, err := os.UserConfigDir()
	if err != nil {
		return "", err
	}
	return filepath.Join(dir, "atellar", "config.json"), nil
}

func loadConfig() (*cliConfig, string, error) {
	path, err := configPath()
	if err != nil {
		return nil, "", err
	}
	cfg := &cliConfig{Contexts: map[string]*hubContext{}}
	b, err := os.ReadFile(path)
	if errors.Is(err, os.ErrNotExist) {
		return cfg, path, nil
	}
	if err != nil {
		return nil, "", err
	}
	if err := json.Unmarshal(b, cfg); err != nil {
		return nil, "", fmt.Errorf("%s: %w", path, err)
	}
	if cfg.Contexts == nil {
		cfg.Contexts = map[string]*hubContext{}
	}
	return cfg, path, nil
}

// save writes the file readable by its owner only: it holds API keys.
func (c *cliConfig) save(path string) error {
	b, err := json.MarshalIndent(c, "", "  ")
	if err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return err
	}
	return os.WriteFile(path, b, 0o600)
}

// client connects to the Hub of the selected context (--context, else the
// current one).
func (e *env) client() (*client.Client, error) {
	if e.hub != nil {
		return e.hub, nil
	}
	cfg, path, err := loadConfig()
	if err != nil {
		return nil, err
	}
	name := cmp.Or(e.context, cfg.Current)
	hc := cfg.Contexts[name]
	if hc == nil {
		return nil, errors.New("no Hub selected; run `atellar login` first")
	}
	if e.hub, err = client.New(hc.Hub, hc.Token, []byte(hc.CAPEM)); err != nil {
		return nil, err
	}
	if time.Since(hc.Renewed) > auth.KeyTTL/3 {
		e.renew(cfg, path, hc)
	}
	return e.hub, nil
}

// renew replaces the context's API key. The Hub admin token cannot be
// renewed and is kept; an unreachable Hub leaves the key for the next
// command to renew.
func (e *env) renew(cfg *cliConfig, path string, hc *hubContext) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	res, err := e.hub.APIKeys.RenewApiKey(ctx, connect.NewRequest(&v1.RenewApiKeyRequest{}))
	switch {
	case err == nil:
		c, err := client.New(hc.Hub, res.Msg.GetSecret(), []byte(hc.CAPEM))
		if err != nil {
			return
		}
		e.hub, hc.Token = c, res.Msg.GetSecret()
	case connect.CodeOf(err) != connect.CodeFailedPrecondition:
		return
	}
	hc.Renewed = time.Now()
	if err := cfg.save(path); err != nil {
		fmt.Fprintf(os.Stderr, "warning: saving the renewed API key: %v\n", err)
	}
}

func (e *env) loginCmd() *cobra.Command {
	var hub, token, caHash, name string
	cmd := &cobra.Command{
		Use:   "login",
		Short: "Save a Hub and an API key as a context and select it",
		Long: `Save a Hub and an API key as a context and select it. The Hub is
trusted through its CA hash (printed by the Hub at start and with every
join token).`,
		Args: cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			if hub == "" || token == "" || caHash == "" {
				return errors.New("--hub, --token and --ca-cert-hash are required")
			}
			caPEM, err := pki.FetchCA(cmd.Context(), hub, caHash)
			if err != nil {
				return err
			}
			c, err := client.New(hub, token, caPEM)
			if err != nil {
				return err
			}
			who, err := c.APIKeys.WhoAmI(cmd.Context(), connect.NewRequest(&v1.WhoAmIRequest{}))
			if err != nil {
				return err
			}
			cfg, path, err := loadConfig()
			if err != nil {
				return err
			}
			name = cmp.Or(name, hub)
			cfg.Contexts[name] = &hubContext{Hub: hub, Token: token, CAPEM: string(caPEM), Renewed: time.Now()}
			cfg.Current = name
			if err := cfg.save(path); err != nil {
				return err
			}
			_, err = fmt.Fprintf(e.out, "logged in to %s as %s; context %q selected\n", hub, who.Msg.GetSubject(), name)
			return err
		},
	}
	f := cmd.Flags()
	f.StringVar(&hub, "hub", "", "Hub address (host:port)")
	f.StringVar(&token, "token", "", "API key or the Hub admin token")
	f.StringVar(&caHash, "ca-cert-hash", "", "Hub CA hash (sha256:...)")
	f.StringVar(&name, "name", "", "context name (default: the Hub address)")
	return cmd
}

func (e *env) contextsCmd() *cobra.Command {
	cmd := &cobra.Command{Use: "contexts", Short: "List and select saved Hubs"}
	cmd.AddCommand(&cobra.Command{
		Use: "list", Short: "List contexts", Args: cobra.NoArgs,
		RunE: func(*cobra.Command, []string) error {
			cfg, _, err := loadConfig()
			if err != nil {
				return err
			}
			t := newTable(e.out, "CURRENT", "NAME", "HUB")
			for _, name := range slices.Sorted(maps.Keys(cfg.Contexts)) {
				cur := ""
				if name == cfg.Current {
					cur = "*"
				}
				t.row(cur, name, cfg.Contexts[name].Hub)
			}
			return t.flush()
		},
	}, &cobra.Command{
		Use: "use NAME", Short: "Select a context", Args: cobra.ExactArgs(1),
		RunE: func(_ *cobra.Command, args []string) error {
			return editConfig(func(cfg *cliConfig) error {
				if cfg.Contexts[args[0]] == nil {
					return fmt.Errorf("no context %q", args[0])
				}
				cfg.Current = args[0]
				return nil
			})
		},
	}, &cobra.Command{
		Use: "delete NAME", Short: "Delete a context", Args: cobra.ExactArgs(1),
		RunE: func(_ *cobra.Command, args []string) error {
			return editConfig(func(cfg *cliConfig) error {
				delete(cfg.Contexts, args[0])
				if cfg.Current == args[0] {
					cfg.Current = ""
				}
				return nil
			})
		},
	})
	return cmd
}

func editConfig(change func(*cliConfig) error) error {
	cfg, path, err := loadConfig()
	if err != nil {
		return err
	}
	if err := change(cfg); err != nil {
		return err
	}
	return cfg.save(path)
}
