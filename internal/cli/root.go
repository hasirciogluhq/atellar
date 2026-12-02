// Package cli is the atellar command line. One binary covers every role:
// running the Hub, a Manager, the node agent and the system workloads, and
// operating everything through the Hub API.
package cli

import (
	"context"
	"fmt"
	"io"
	"log/slog"
	"os"
	"os/signal"
	"strings"
	"syscall"

	"github.com/spf13/cobra"

	"github.com/hasirciogluhq/atellar/client"
	"github.com/hasirciogluhq/atellar/internal/host"
	"github.com/hasirciogluhq/atellar/internal/version"
)

// env is shared by every command of one invocation.
type env struct {
	out  io.Writer
	host host.Host
	// context and output are global flags; hub is the client, made on
	// first use.
	context string
	output  string
	hub     *client.Client
}

// NewRoot builds the command tree writing to out; h decides where machine
// level files go.
func NewRoot(out io.Writer, h host.Host) *cobra.Command {
	e := &env{out: out, host: h}
	root := &cobra.Command{
		Use:           "atellar",
		Short:         "Run and operate Atellar",
		Version:       version.Version,
		SilenceUsage:  true,
		SilenceErrors: true,
	}
	root.SetOut(out)
	root.PersistentFlags().StringVar(&e.context, "context", os.Getenv("ATELLAR_CONTEXT"), "saved Hub to use (ATELLAR_CONTEXT)")
	root.PersistentFlags().StringVarP(&e.output, "output", "o", "table", "output format: table or json")
	root.AddCommand(e.hubCmd(), e.managerCmd(), e.agentCmd(), e.dnsCmd(), e.ingressCmd(), e.versionCmd(), e.loginCmd(), e.contextsCmd(), e.whoamiCmd(), e.flowsCmd(), e.auditCmd())
	for _, k := range kinds {
		root.AddCommand(e.kindCmd(k))
	}
	return root
}

func (e *env) versionCmd() *cobra.Command {
	return &cobra.Command{
		Use:   "version",
		Short: "Print the version",
		Args:  cobra.NoArgs,
		RunE: func(*cobra.Command, []string) error {
			_, err := fmt.Fprintln(e.out, version.Version)
			return err
		},
	}
}

// Execute runs atellar with the process arguments.
func Execute() {
	if err := NewRoot(os.Stdout, host.Host{}).Execute(); err != nil {
		fmt.Fprintln(os.Stderr, "error:", err)
		os.Exit(1)
	}
}

// signalContext ends on SIGINT or SIGTERM.
func signalContext() (context.Context, context.CancelFunc) {
	return signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
}

func logger() *slog.Logger {
	return slog.New(slog.NewTextHandler(os.Stderr, nil))
}

// envDefault returns the environment variable or fallback, so every
// service flag can also be set from the environment (systemd, Docker).
func envDefault(name, fallback string) string {
	if v, ok := os.LookupEnv(name); ok {
		return v
	}
	return fallback
}

func splitList(s string) []string {
	var out []string
	for part := range strings.SplitSeq(s, ",") {
		if part = strings.TrimSpace(part); part != "" {
			out = append(out, part)
		}
	}
	return out
}
