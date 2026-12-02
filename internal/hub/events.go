package hub

import (
	"context"
	"net/http"

	"connectrpc.com/connect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/api/atellar/v1/atellarv1connect"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// Events are forwarded by Managers and kept for an hour.
func (h *Hub) events() kindAPI[v1.Event, *v1.Event, struct{}, v1.ListEventsResponse, v1.EventEvent] {
	return kindAPI[v1.Event, *v1.Event, struct{}, v1.ListEventsResponse, v1.EventEvent]{
		kind: store.Events, service: "EventService", singular: "Event", plural: "Events",
		list:  func(items []*v1.Event) *v1.ListEventsResponse { return &v1.ListEventsResponse{Items: items} },
		event: func(t v1.EventType, o *v1.Event) *v1.EventEvent { return &v1.EventEvent{Type: t, Object: o} },
	}
}

// mountAudit serves the audit log.
func (h *Hub) mountAudit(mux *http.ServeMux) {
	proc := "/atellar.v1.AuditService/ListAudit"
	mux.Handle(proc, connect.NewUnaryHandler(proc, func(ctx context.Context, req *connect.Request[v1.ListAuditRequest]) (*connect.Response[v1.ListAuditResponse], error) {
		if err := h.authorize(ctx, "audit", auth.Read, ""); err != nil {
			return nil, err
		}
		items, err := h.store.ListAudit(ctx, req.Msg.GetSubject(), int(req.Msg.GetLimit()))
		if err != nil {
			return nil, storeErr(err)
		}
		return connect.NewResponse(&v1.ListAuditResponse{Items: items}), nil
	}, h.handlerOptions()...))
}

// mountFlows serves recent flows and a live stream of new ones.
func (h *Hub) mountFlows(mux *http.ServeMux) {
	opts := h.handlerOptions()
	list := "/atellar.v1.FlowService/ListFlows"
	mux.Handle(list, connect.NewUnaryHandler(list, func(ctx context.Context, req *connect.Request[v1.FlowsRequest]) (*connect.Response[v1.ListFlowsResponse], error) {
		if err := h.authorize(ctx, "flows", auth.Read, req.Msg.GetNamespace()); err != nil {
			return nil, err
		}
		items, err := h.store.ListFlows(ctx, req.Msg)
		if err != nil {
			return nil, storeErr(err)
		}
		return connect.NewResponse(&v1.ListFlowsResponse{Items: items}), nil
	}, opts...))

	watch := "/atellar.v1.FlowService/WatchFlows"
	mux.Handle(watch, connect.NewServerStreamHandler(watch, func(ctx context.Context, req *connect.Request[v1.FlowsRequest], s *connect.ServerStream[v1.Flow]) error {
		if err := h.authorize(ctx, "flows", auth.Read, req.Msg.GetNamespace()); err != nil {
			return err
		}
		sub := h.flows.Subscribe(func(f *v1.Flow) bool { return store.FlowMatches(f, req.Msg) })
		defer sub.Cancel()
		ctx, cancel := context.WithCancel(ctx)
		defer cancel()
		remote := make(chan *v1.Flow)
		if req.Header().Get(forwardedHeader) == "" {
			for _, addr := range h.peers(ctx) {
				go h.peerFlows(ctx, addr, req, remote)
			}
		}
		for {
			var f *v1.Flow
			select {
			case <-ctx.Done():
				return nil
			case f = <-remote:
			case local, ok := <-sub.C():
				if !ok {
					return connect.NewError(connect.CodeUnavailable, errSlow)
				}
				f = local
			}
			if err := s.Send(f); err != nil {
				return err
			}
		}
	}, opts...))
}

// peerFlows passes on the flows the Managers of another Hub send, until ctx
// ends or that Hub goes away (flows of Hubs started later are not watched).
func (h *Hub) peerFlows(ctx context.Context, addr string, req *connect.Request[v1.FlowsRequest], out chan<- *v1.Flow) {
	res, err := atellarv1connect.NewFlowServiceClient(h.peerClient(), "https://"+addr).WatchFlows(ctx, forward(req, req.Msg))
	if err != nil {
		h.log.Warn("watch flows of hub", "hub", addr, "err", err)
		return
	}
	defer res.Close()
	for res.Receive() {
		select {
		case out <- res.Msg():
		case <-ctx.Done():
			return
		}
	}
}
