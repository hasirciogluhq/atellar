package hub

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"net/http"
	"strings"
	"time"

	"connectrpc.com/connect"
	"golang.org/x/net/http2"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/api/atellar/v1/atellarv1connect"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/pki"
)

// Several Hubs may share one database and all serve the API, but a Manager
// streams to only one of them. Each Hub with an advertise address announces
// itself and the clusters whose stream it holds as keys with a TTL; the
// others send what needs a stream to that Hub: Manager messages through
// Relay, container logs by forwarding the call. Flow watches gather the
// flows of every Hub.
const (
	peerTTL     = time.Minute
	peerRefresh = peerTTL / 3
	peerPrefix  = "hub/peer/"
	// forwardedHeader marks a call one Hub forwarded to another; it is served
	// locally, never forwarded again.
	forwardedHeader = "Atellar-Forwarded"
)

func holderKey(cluster string) string { return "hub/cluster/" + cluster }

// announce renews this Hub's peer key and the keys of the clusters it holds.
func (h *Hub) announce(ctx context.Context) {
	if h.cfg.Advertise == "" {
		return
	}
	h.mu.Lock()
	clusters := make([]string, 0, len(h.managers))
	for c := range h.managers {
		clusters = append(clusters, c)
	}
	h.mu.Unlock()
	if err := h.store.SetKey(ctx, peerPrefix+h.cfg.Advertise, nil, peerTTL); err != nil {
		h.log.Warn("announce hub", "err", err)
	}
	for _, c := range clusters {
		h.hold(ctx, c)
	}
}

// hold records that this Hub holds the cluster's Manager stream.
func (h *Hub) hold(ctx context.Context, cluster string) {
	if h.cfg.Advertise == "" {
		return
	}
	if err := h.store.SetKey(ctx, holderKey(cluster), []byte(h.cfg.Advertise), peerTTL); err != nil {
		h.log.Warn("announce cluster", "cluster", cluster, "err", err)
	}
}

// holder returns the address of the other Hub holding the cluster's
// Manager stream, or "" when no other Hub holds it.
func (h *Hub) holder(ctx context.Context, cluster string) string {
	keys, err := h.store.ListKeys(ctx, holderKey(cluster))
	if err != nil {
		return ""
	}
	if addr := string(keys[holderKey(cluster)]); addr != h.cfg.Advertise {
		return addr
	}
	return ""
}

// release drops the holder key of a cluster whose stream this Hub lost,
// unless another Hub took it over already, and reports whether the cluster
// is now without a Manager stream.
func (h *Hub) release(ctx context.Context, cluster string) bool {
	if h.cfg.Advertise == "" {
		return true
	}
	if h.holder(ctx, cluster) != "" {
		return false
	}
	_ = h.store.DeleteKey(ctx, holderKey(cluster))
	return true
}

// peers returns the addresses of the other live Hubs.
func (h *Hub) peers(ctx context.Context) []string {
	keys, err := h.store.ListKeys(ctx, peerPrefix)
	if err != nil {
		return nil
	}
	var out []string
	for k := range keys {
		if addr := strings.TrimPrefix(k, peerPrefix); addr != h.cfg.Advertise {
			out = append(out, addr)
		}
	}
	return out
}

// peerClient is the HTTP/2 client of every Hub to Hub call; Hubs trust
// each other through the shared CA.
func (h *Hub) peerClient() *http.Client {
	h.peerOnce.Do(func() {
		pool := x509.NewCertPool()
		pool.AppendCertsFromPEM(h.CAPEM())
		h.peerHTTP = &http.Client{Transport: &http2.Transport{TLSClientConfig: &tls.Config{
			MinVersion: tls.VersionTLS12, RootCAs: pool, ServerName: pki.ServerName, NextProtos: []string{"h2"},
		}}}
	})
	return h.peerHTTP
}

// forward copies the caller's credential onto a call to another Hub and
// marks it forwarded.
func forward[T any](from connect.AnyRequest, msg *T) *connect.Request[T] {
	r := connect.NewRequest(msg)
	r.Header().Set("Authorization", from.Header().Get("Authorization"))
	r.Header().Set(forwardedHeader, "1")
	return r
}

// deliver queues a message for a cluster's Manager, on this Hub's stream or
// through the Hub holding it. It reports false when no Hub holds the
// stream (the Manager resyncs on reconnect).
func (h *Hub) deliver(ctx context.Context, cluster string, msg *v1.HubUpdate) bool {
	if h.sendToManager(cluster, msg) {
		return true
	}
	addr := h.holder(ctx, cluster)
	if addr == "" {
		return false
	}
	r := connect.NewRequest(&v1.RelayRequest{Cluster: cluster, Update: msg})
	r.Header().Set("Authorization", "Bearer "+h.cfg.AdminToken)
	res, err := atellarv1connect.NewHubServiceClient(h.peerClient(), "https://"+addr).Relay(ctx, r)
	if err != nil {
		h.log.Warn("relay to hub", "hub", addr, "cluster", cluster, "err", err)
		return false
	}
	return res.Msg.GetDelivered()
}

func (s hubService) Relay(_ context.Context, req *connect.Request[v1.RelayRequest]) (*connect.Response[v1.RelayResponse], error) {
	if !auth.Equal(strings.TrimPrefix(req.Header().Get("Authorization"), "Bearer "), s.h.cfg.AdminToken) {
		return nil, connect.NewError(connect.CodePermissionDenied, errors.New("only Hubs may relay"))
	}
	return connect.NewResponse(&v1.RelayResponse{Delivered: s.h.sendToManager(req.Msg.GetCluster(), req.Msg.GetUpdate())}), nil
}
