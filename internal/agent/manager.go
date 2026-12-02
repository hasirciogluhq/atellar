package agent

import (
	"context"
	"time"

	"connectrpc.com/connect"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/api/atellar/v1/atellarv1connect"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/pki"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

// heartbeatEvery is how often the node's status is re-sent.
const heartbeatEvery = 10 * time.Second

func (a *Agent) managerClient(addr string) (atellarv1connect.ManagerServiceClient, error) {
	client, err := pki.HTTPClient(a.caPEM)
	if err != nil {
		return nil, err
	}
	return atellarv1connect.NewManagerServiceClient(client, "https://"+addr, connect.WithInterceptors(auth.Bearer(a.apiKey))), nil
}

// syncManager holds one stream to the Manager (see stream.Follow): the
// node's state goes up as a feed, desired state comes down into a mirror.
// Losing it changes nothing on the node; the agent keeps the last state.
func (a *Agent) syncManager(ctx context.Context, addr string) error {
	client, err := a.managerClient(addr)
	if err != nil {
		return err
	}
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()
	bidi := client.Sync(ctx)
	a.mu.Lock()
	a.desired.Reset()
	a.manager = addr
	a.mu.Unlock()
	defer a.setManagerUp(false)

	// One writer: the stream is not safe for concurrent sends.
	state := make(chan *v1.Changes)
	go func() {
		_ = a.state.Serve(ctx, func(c *v1.Changes) error {
			select {
			case state <- c:
				return nil
			case <-ctx.Done():
				return ctx.Err()
			}
		})
	}()
	go func() {
		defer cancel()
		// The writer owns the request side and closes it when ctx ends: the
		// HTTP/2 transport does not see a canceled ctx while it waits for
		// request data, so Receive would block forever.
		defer func() { _ = bidi.CloseRequest() }()
		for {
			var msg *v1.AgentMessage
			select {
			case <-ctx.Done():
				return
			case c := <-state:
				msg = &v1.AgentMessage{Msg: &v1.AgentMessage_State{State: c}}
			case msg = <-a.out:
			}
			if bidi.Send(msg) != nil {
				return
			}
		}
	}()

	for {
		u, err := bidi.Receive()
		if err != nil {
			return err
		}
		switch msg := u.Msg.(type) {
		case *v1.AgentUpdate_Changes:
			a.mu.Lock()
			changed := len(a.desired.Apply(msg.Changes)) > 0
			synced := a.desired.Synced()
			a.mu.Unlock()
			if synced {
				a.setManagerUp(true)
			}
			if changed && synced {
				a.kick()
			}
		case *v1.AgentUpdate_Log:
			a.logRequest(ctx, msg.Log)
		}
	}
}

func (a *Agent) setManagerUp(up bool) {
	a.mu.Lock()
	a.managerUp = up
	a.mu.Unlock()
}

// send queues a message for the Manager; it is dropped while the Manager
// is unreachable (peer health, events, flows and logs are best effort).
func (a *Agent) send(msg *v1.AgentMessage) bool {
	select {
	case a.out <- msg:
		return true
	default:
		return false
	}
}

// logRequest starts or cancels serving a container log.
func (a *Agent) logRequest(ctx context.Context, r *v1.LogRequest) {
	a.mu.Lock()
	defer a.mu.Unlock()
	if r.GetCancel() {
		if stop := a.logs[r.GetId()]; stop != nil {
			stop()
		}
		return
	}
	ctx, stop := context.WithCancel(ctx)
	a.logs[r.GetId()] = stop
	go func() {
		defer func() {
			stop()
			a.mu.Lock()
			delete(a.logs, r.GetId())
			a.mu.Unlock()
		}()
		serveLog(ctx, logPath(a.cfg.LogDir, r.GetNamespace(), r.GetName()), r, func(d *v1.LogData) bool {
			select {
			case a.out <- &v1.AgentMessage{Msg: &v1.AgentMessage_Log{Log: d}}:
				return true
			case <-ctx.Done():
				return false
			}
		})
	}()
}

// heartbeat re-sends the node's status, with addresses re-read each time.
func (a *Agent) heartbeat(ctx context.Context) {
	facts := hostFacts()
	facts.WireguardPublicKey = a.wgPublicKey
	t := time.NewTicker(heartbeatEvery)
	defer t.Stop()
	for {
		st := proto.Clone(facts).(*v1.NodeStatus)
		st.Addresses, st.LastHeartbeat = hostAddresses(), timestamppb.Now()
		a.state.Put(stream.Key("nodes", "/"+a.node), stream.Wrap(&v1.Node{Meta: &v1.Meta{Name: a.node}, Status: st}))
		select {
		case <-ctx.Done():
			return
		case <-t.C:
		}
	}
}

// renew replaces the node's API key and certificate well before the key
// expires; the Manager forwards the call to the Hub.
func (a *Agent) renew(ctx context.Context) {
	t := time.NewTicker(auth.KeyTTL / 3)
	defer t.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-t.C:
		}
		if err := a.renewOnce(ctx); err != nil {
			a.log.Warn("renew node credentials", "err", err)
		}
	}
}

func (a *Agent) renewOnce(ctx context.Context) error {
	key, keyPEM, err := pki.NewKey()
	if err != nil {
		return err
	}
	csr, err := pki.NewCSR(key)
	if err != nil {
		return err
	}
	a.mu.Lock()
	addr := a.manager
	a.mu.Unlock()
	client, err := a.managerClient(addr)
	if err != nil {
		return err
	}
	ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	res, err := client.RenewNode(ctx, connect.NewRequest(&v1.RenewNodeRequest{CsrPem: string(csr), Node: a.node}))
	if err != nil {
		return err
	}
	if err := a.kp.Set([]byte(res.Msg.GetCertPem()), keyPEM, a.caPEM); err != nil {
		return err
	}
	a.mu.Lock()
	next := *a.creds
	next.APIKey, next.CertPEM, next.KeyPEM = res.Msg.GetApiKey(), res.Msg.GetCertPem(), string(keyPEM)
	a.creds = &next
	a.mu.Unlock()
	return next.Save(a.cfg.CredentialsPath)
}

func (a *Agent) apiKey() string {
	a.mu.Lock()
	defer a.mu.Unlock()
	return a.creds.APIKey
}
