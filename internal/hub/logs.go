package hub

import (
	"context"
	"errors"
	"net/http"
	"time"

	"connectrpc.com/connect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/api/atellar/v1/atellarv1connect"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/store"
)

var errSlow = errors.New("client too slow; watch again")

// logTimeout ends a non-follow request whose node never answers.
const logTimeout = 30 * time.Second

// mountLogs serves container logs: the request travels Hub -> Manager ->
// agent on the sync streams and the lines come back the same way.
func (h *Hub) mountLogs(mux *http.ServeMux) {
	proc := "/atellar.v1.ContainerService/Logs"
	mux.Handle(proc, connect.NewServerStreamHandler(proc, func(ctx context.Context, req *connect.Request[v1.LogsRequest], s *connect.ServerStream[v1.LogLine]) error {
		m := req.Msg
		if err := h.authorize(ctx, "containers", auth.Read, m.GetNamespace()); err != nil {
			return err
		}
		c, err := store.Table[*v1.Container]{S: h.store, Kind: store.Containers}.Get(ctx, m.GetNamespace(), m.GetName())
		if err != nil {
			return storeErr(err)
		}
		cluster := c.GetStatus().GetCluster()
		if !h.holds(cluster) && req.Header().Get(forwardedHeader) == "" {
			if addr := h.holder(ctx, cluster); addr != "" {
				return h.forwardLogs(ctx, addr, req, s)
			}
		}
		id := store.NewID("log")
		ch := make(chan *v1.LogData, 64)
		h.mu.Lock()
		h.logs[id] = ch
		h.mu.Unlock()
		defer func() {
			h.mu.Lock()
			delete(h.logs, id)
			h.mu.Unlock()
		}()
		lr := &v1.LogRequest{Id: id, Namespace: m.GetNamespace(), Name: m.GetName(), Follow: m.GetFollow(), Tail: m.GetTail()}
		if !h.sendToManager(cluster, &v1.HubUpdate{Msg: &v1.HubUpdate_Log{Log: lr}}) {
			return connect.NewError(connect.CodeUnavailable, errors.New("the container's cluster is not connected"))
		}
		defer h.sendToManager(cluster, &v1.HubUpdate{Msg: &v1.HubUpdate_Log{Log: &v1.LogRequest{Id: id, Cancel: true}}})
		var timeout <-chan time.Time
		if !m.GetFollow() {
			timeout = time.After(logTimeout)
		}
		for {
			select {
			case <-ctx.Done():
				return nil
			case <-timeout:
				return connect.NewError(connect.CodeDeadlineExceeded, errors.New("node did not answer"))
			case d := <-ch:
				for _, l := range d.GetLines() {
					if err := s.Send(l); err != nil {
						return err
					}
				}
				if d.GetError() != "" {
					return connect.NewError(connect.CodeUnavailable, errors.New(d.GetError()))
				}
				if d.GetDone() {
					return nil
				}
			}
		}
	}, h.handlerOptions()...))
}

// forwardLogs serves a logs call through the Hub holding the container's
// cluster stream.
func (h *Hub) forwardLogs(ctx context.Context, addr string, req *connect.Request[v1.LogsRequest], s *connect.ServerStream[v1.LogLine]) error {
	res, err := atellarv1connect.NewContainerServiceClient(h.peerClient(), "https://"+addr).Logs(ctx, forward(req, req.Msg))
	if err != nil {
		return err
	}
	defer res.Close()
	for res.Receive() {
		if err := s.Send(res.Msg()); err != nil {
			return err
		}
	}
	return res.Err()
}
