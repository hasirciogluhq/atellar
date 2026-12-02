package origin

import (
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/netip"
	"net/url"
	"strconv"
	"time"

	"github.com/hasirciogluhq/atellar/internal/pki"
)

// Errors a node answers a tunnel with.
var (
	ErrNotLocal    = errors.New("origin: target is not on the node")
	ErrUnreachable = errors.New("origin: container unreachable")
)

// Dialer opens tunnels to containers through the origin Server of their
// node. It keeps one HTTP/2 connection per node, reuses it for all streams
// and dials a new one when it breaks.
type Dialer struct {
	rt *http.Transport
}

// NewDialer authenticates with the ingress certificate in kp and trusts node
// certificates signed by caPEM.
func NewDialer(kp *pki.KeyPair, caPEM []byte) (*Dialer, error) {
	// No ServerName: the transport checks every node certificate against the
	// backbone IP it dials.
	cfg, err := pki.ClientConfig(caPEM, "", kp)
	if err != nil {
		return nil, err
	}
	cfg.MinVersion = tls.VersionTLS13
	var protos http.Protocols
	protos.SetHTTP2(true)
	return &Dialer{rt: &http.Transport{
		TLSClientConfig: cfg,
		Protocols:       &protos,
		// Close connections to nodes that no longer host backends.
		IdleConnTimeout: 5 * time.Minute,
		// Pings find connections that died without a FIN (node down, backbone
		// path lost), so new streams do not hang on them.
		HTTP2: &http.HTTP2Config{SendPingTimeout: 30 * time.Second},
	}}, nil
}

// Dial opens a stream to t through the node with backbone IP node. Like
// net.Dialer, ctx bounds only the dial; the stream lives until Close.
func (d *Dialer) Dial(ctx context.Context, node netip.Addr, t Target) (net.Conn, error) {
	pr, pw := io.Pipe()
	streamCtx, cancel := context.WithCancel(context.WithoutCancel(ctx))
	stop := context.AfterFunc(ctx, cancel)
	tunnel := netip.AddrPortFrom(node, Port)
	target := netip.AddrPortFrom(t.IP, t.Port)
	req := (&http.Request{
		Method: http.MethodConnect,
		URL:    &url.URL{Scheme: "https", Host: tunnel.String()},
		Host:   target.String(),
		Header: http.Header{namespaceHeader: {strconv.FormatUint(uint64(t.NamespaceID), 10)}},
		Body:   pr,
	}).WithContext(streamCtx)
	res, err := d.rt.RoundTrip(req)
	if !stop() && err == nil {
		// ctx ended during the dial and already canceled the stream.
		res.Body.Close()
		err = ctx.Err()
	}
	if err == nil && res.StatusCode != http.StatusOK {
		res.Body.Close()
		switch res.StatusCode {
		case http.StatusForbidden:
			err = ErrNotLocal
		case http.StatusBadGateway:
			err = ErrUnreachable
		default:
			err = fmt.Errorf("origin: unexpected status %s", res.Status)
		}
	}
	if err != nil {
		cancel()
		return nil, fmt.Errorf("tunnel to %s in namespace %d via %s: %w", target, t.NamespaceID, node, err)
	}
	return &conn{
		body:   res.Body,
		w:      pw,
		cancel: cancel,
		local:  net.TCPAddrFromAddrPort(tunnel),
		remote: net.TCPAddrFromAddrPort(target),
	}, nil
}

// conn is one tunnel stream. CloseWrite ends the stream's request side: the
// container reads EOF and its replies still arrive. The container closing
// its side ends the whole stream: Read returns EOF and later writes fail.
// Close aborts both directions. LocalAddr is the node's tunnel address,
// RemoteAddr the container. Deadlines are not supported.
type conn struct {
	body          io.ReadCloser
	w             *io.PipeWriter
	cancel        context.CancelFunc
	local, remote net.Addr
}

func (c *conn) Read(p []byte) (int, error)  { return c.body.Read(p) }
func (c *conn) Write(p []byte) (int, error) { return c.w.Write(p) }
func (c *conn) CloseWrite() error           { return c.w.Close() }

func (c *conn) Close() error {
	c.w.Close()
	c.body.Close()
	c.cancel()
	return nil
}

func (c *conn) LocalAddr() net.Addr              { return c.local }
func (c *conn) RemoteAddr() net.Addr             { return c.remote }
func (c *conn) SetDeadline(time.Time) error      { return errors.ErrUnsupported }
func (c *conn) SetReadDeadline(time.Time) error  { return errors.ErrUnsupported }
func (c *conn) SetWriteDeadline(time.Time) error { return errors.ErrUnsupported }
