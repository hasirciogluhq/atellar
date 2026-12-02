package stream

import (
	"context"
	"errors"
	"log/slog"
	"os"

	"connectrpc.com/connect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/api/atellar/v1/atellarv1connect"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/pki"
)

// Workload is a system workload's (DNS, ingress) link to its Manager, set
// up from the environment the Manager gives its containers.
type Workload struct {
	Manager    string // host:port
	Token      string
	CAPEM      []byte
	Node       string
	BackboneIP string
}

// WorkloadFromEnv reads ATELLAR_MANAGER, ATELLAR_TOKEN, ATELLAR_CA,
// ATELLAR_NODE and ATELLAR_BACKBONE_IP.
func WorkloadFromEnv() (*Workload, error) {
	w := &Workload{
		Manager: os.Getenv("ATELLAR_MANAGER"), Token: os.Getenv("ATELLAR_TOKEN"), CAPEM: []byte(os.Getenv("ATELLAR_CA")),
		Node: os.Getenv("ATELLAR_NODE"), BackboneIP: os.Getenv("ATELLAR_BACKBONE_IP"),
	}
	if w.Manager == "" || w.Token == "" || len(w.CAPEM) == 0 || w.Node == "" {
		return nil, errors.New("ATELLAR_MANAGER, ATELLAR_TOKEN, ATELLAR_CA and ATELLAR_NODE must be set; system workloads run as Atellar DaemonSets")
	}
	return w, nil
}

// Subscribe keeps the workload's stream open until ctx ends. Every stream
// starts with a call to reset (callers Reset their Mirror, keeping what
// they have until the new snapshot completes); then every update from the
// Manager goes to handle. Both run on one goroutine. out carries messages
// to the Manager, such as certificate requests.
func (w *Workload) Subscribe(ctx context.Context, log *slog.Logger, kinds []string, out <-chan *v1.WorkloadMessage, reset func(), handle func(*v1.WorkloadUpdate)) error {
	client, err := pki.HTTPClient(w.CAPEM)
	if err != nil {
		return err
	}
	bearer := connect.WithInterceptors(auth.Bearer(func() string { return w.Token }))
	Follow(ctx, []string{w.Manager}, log, func(ctx context.Context, addr string) error {
		ctx, cancel := context.WithCancel(ctx)
		defer cancel()
		bidi := atellarv1connect.NewManagerServiceClient(client, "https://"+addr, bearer).Subscribe(ctx)
		if err := bidi.Send(&v1.WorkloadMessage{Msg: &v1.WorkloadMessage_Subscribe{Subscribe: &v1.Subscribe{Kinds: kinds, Node: w.Node}}}); err != nil {
			_ = bidi.CloseRequest()
			return err
		}
		// The writer owns the request side and closes it when ctx ends: the
		// HTTP/2 transport does not see a canceled ctx while it waits for
		// request data, so Receive would block forever.
		go func() {
			defer cancel()
			defer func() { _ = bidi.CloseRequest() }()
			for {
				select {
				case <-ctx.Done():
					return
				case msg := <-out:
					if bidi.Send(msg) != nil {
						return
					}
				}
			}
		}()
		reset()
		for {
			u, err := bidi.Receive()
			if err != nil {
				return err
			}
			handle(u)
		}
	})
	return ctx.Err()
}
