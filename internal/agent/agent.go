// Package agent runs a node: it holds the stream to its Manager, runs the
// node's containers through containerd and programs the node's network. It
// is the source of truth for what runs on the node and keeps running
// everything when the Manager is unreachable.
package agent

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"maps"
	"net"
	"net/netip"
	"os"
	"path/filepath"
	"sync"
	"time"

	"golang.zx2c4.com/wireguard/wgctrl/wgtypes"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/agent/runtime"
	"github.com/hasirciogluhq/atellar/internal/network/datapath"
	"github.com/hasirciogluhq/atellar/internal/pki"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

const (
	// tick paces peer health reports and fencing; the network is
	// re-applied on every desired change and every netEvery ticks (for
	// changes of the host's default routes).
	tick     = 5 * time.Second
	netEvery = 6
)

// Config is how the agent runs on the node.
type Config struct {
	CredentialsPath string
	Containerd      string // containerd socket
	PinDir          string // bpffs directory of the pinned maps
	LogDir          string // container logs
	RunDir          string // tmpfs: Config and Secret files, resolv.conf
	StateDir        string // the specs of the node's containers, for agent restarts
	DNSDomain       string // cluster DNS domain, the containers' search path
}

func DefaultConfig() Config {
	return Config{
		CredentialsPath: "/etc/atellar/agent.json",
		Containerd:      "/run/containerd/containerd.sock",
		PinDir:          datapath.PinDir,
		LogDir:          "/var/log/atellar/containers",
		RunDir:          "/run/atellar",
		StateDir:        "/var/lib/atellar",
		DNSDomain:       "atellar.internal",
	}
}

// network is the node's data plane as the agent uses it (netNode); tests
// use a fake. Host network containers are never attached.
type network interface {
	// attach creates the container's network namespace and interface, or
	// finds them after an agent restart, and returns the namespace path.
	attach(c *v1.Container, ns *v1.Namespace) (netns string, err error)
	// detach removes them by runtime ID.
	detach(id string) error
	// cgroup maps a task's cgroup to its domain for socket load balancing;
	// old is the previous task's cgroup (0 for none), new 0 only removes.
	cgroup(old, new uint64, ns *v1.Namespace) error
	// dialer reaches addresses in the namespace's routing domain.
	dialer(ns *v1.Namespace) func(ctx context.Context, network, addr string) (net.Conn, error)
	apply(s netState) error
	health() []*v1.PeerState
	// container names the container behind a host veth.
	container(ifindex int) (namespace, name string)
	// run serves the origin tunnels and reads flow records until ctx ends.
	run(ctx context.Context, flow func(datapath.Flow))
}

type Agent struct {
	cfg         Config
	log         *slog.Logger
	rt          containerRuntime
	net         network
	kp          *pki.KeyPair
	caPEM       []byte
	node        string
	cluster     string
	wgPublicKey string
	ctx         context.Context // of Run; supervisors live in it

	state *stream.Feed
	out   chan *v1.AgentMessage
	wake  chan struct{}
	flows *flowTable

	mu           sync.Mutex
	creds        *Credentials
	desired      *stream.Mirror
	synced       map[string]*v1.Resource // desired state of the last full sync
	dataSnapshot data                    // its Configs and Secrets
	manager      string
	managerUp    bool
	logs         map[string]context.CancelFunc
	sups         map[string]*supervisor // by container key
	existing     map[string]runtime.Info
}

// New opens the node's credentials, containerd and network.
func New(cfg Config, log *slog.Logger) (*Agent, error) {
	creds, err := LoadCredentials(cfg.CredentialsPath)
	if err != nil {
		return nil, err
	}
	kp, err := pki.NewKeyPair([]byte(creds.CertPEM), []byte(creds.KeyPEM), []byte(creds.CAPEM), nil)
	if err != nil {
		return nil, err
	}
	backboneIP, err := netip.ParseAddr(creds.BackboneIP)
	if err != nil {
		return nil, fmt.Errorf("backbone IP: %w", err)
	}
	rt, err := runtime.Open(context.Background(), cfg.Containerd)
	if err != nil {
		return nil, fmt.Errorf("containerd: %w", err)
	}
	n, err := openNetwork(cfg.PinDir, backboneIP, creds.WireGuardKey, kp, []byte(creds.CAPEM), log)
	if err != nil {
		rt.Close()
		return nil, err
	}
	return newAgent(cfg, creds, kp, rt, n, log), nil
}

func newAgent(cfg Config, creds *Credentials, kp *pki.KeyPair, rt containerRuntime, n network, log *slog.Logger) *Agent {
	var wgPublicKey string
	if k, err := wgtypes.ParseKey(creds.WireGuardKey); err == nil {
		wgPublicKey = k.PublicKey().String()
	}
	return &Agent{
		cfg: cfg, log: log, rt: rt, net: n, kp: kp, caPEM: []byte(creds.CAPEM), node: creds.Node, cluster: creds.Cluster,
		wgPublicKey: wgPublicKey,
		state:       stream.NewFeed(), out: make(chan *v1.AgentMessage, 256), wake: make(chan struct{}, 1), flows: newFlowTable(),
		creds: creds, desired: stream.NewMirror(), logs: map[string]context.CancelFunc{}, sups: map[string]*supervisor{},
	}
}

// Run runs the node until ctx ends; containers keep running after it.
func (a *Agent) Run(ctx context.Context) error {
	a.ctx = ctx
	managers := a.creds.Managers
	exits := a.rt.Exits(ctx)
	if err := a.restore(ctx); err != nil {
		return err
	}
	go a.heartbeat(ctx)
	go a.renew(ctx)
	go a.net.run(ctx, func(f datapath.Flow) {
		a.mu.Lock()
		a.flows.add(f)
		a.mu.Unlock()
	})
	go a.dispatchExits(ctx, exits)
	go stream.Follow(ctx, managers, a.log, a.syncManager)
	a.loop(ctx)
	// Supervisors end with ctx without removing anything.
	return nil
}

// restore adopts what runs on the node before the Manager is reachable:
// containers with a saved spec get their supervisor back, the others are
// removed once the Manager's desired state arrives.
func (a *Agent) restore(ctx context.Context) error {
	infos, err := a.rt.List(ctx)
	if err != nil {
		return err
	}
	existing := map[string]runtime.Info{}
	for _, info := range infos {
		if info.Labels[keyLabel] != "" {
			existing[info.ID] = info
		}
	}
	a.mu.Lock()
	defer a.mu.Unlock()
	a.existing = maps.Clone(existing)
	for id := range existing {
		if c, ns, err := a.loadSpec(id); err == nil {
			a.sups[containerKey(c)] = a.newSupervisor(c, ns)
		}
	}
	return nil
}

// adopted hands a supervisor the container that existed when the agent
// started, once.
func (a *Agent) adopted(id string) (runtime.Info, bool) {
	a.mu.Lock()
	defer a.mu.Unlock()
	info, ok := a.existing[id]
	delete(a.existing, id)
	return info, ok
}

func (a *Agent) kick() {
	select {
	case a.wake <- struct{}{}:
	default:
	}
}

func (a *Agent) loop(ctx context.Context) {
	t := time.NewTicker(tick)
	defer t.Stop()
	var f fence
	flowsAt := time.Now()
	for i := 0; ; i++ {
		changed := false
		select {
		case <-ctx.Done():
			return
		case <-a.wake:
			changed = true
		case <-t.C:
		}
		health := a.net.health()
		a.send(&v1.AgentMessage{Msg: &v1.AgentMessage_PeerHealth{PeerHealth: &v1.PeerHealth{Peers: health}}})
		a.mu.Lock()
		f.observe(time.Now(), a.managerUp, health)
		if time.Since(flowsAt) >= flowsEvery {
			flowsAt = time.Now()
			if batch := a.flows.export(a.cluster, a.node, a.net.container); len(batch) > 0 {
				a.send(&v1.AgentMessage{Msg: &v1.AgentMessage_Flows{Flows: &v1.FlowBatch{Flows: batch}}})
			}
		}
		a.mu.Unlock()
		a.reconcile(f.fenced(time.Now()), changed || i%netEvery == 0)
	}
}

// reconcile makes the node match the last fully synced desired state:
// supervisors for wanted containers, removal of the rest, and the network.
func (a *Agent) reconcile(fenced, network bool) {
	a.mu.Lock()
	if a.desired.Synced() {
		a.synced = maps.Clone(a.desired.Items())
	}
	desired := a.synced
	a.mu.Unlock()
	if desired == nil {
		return // nothing from the Manager yet; keep what runs
	}

	d := data{configs: map[string]*v1.Config{}, secrets: map[string]*v1.Secret{}}
	namespaces := map[string]*v1.Namespace{}
	containers := map[string]*v1.Container{}
	ns := netState{namespaces: map[uint32]*v1.Namespace{}, veths: map[string]bool{}}
	for key, r := range desired {
		switch o := stream.Unwrap(r).(type) {
		case *v1.Config:
			d.configs[o.GetMeta().GetNamespace()+"/"+o.GetMeta().GetName()] = o
		case *v1.Secret:
			d.secrets[o.GetMeta().GetNamespace()+"/"+o.GetMeta().GetName()] = o
		case *v1.Namespace:
			namespaces[o.GetMeta().GetName()] = o
		case *v1.Container:
			containers[key] = o
		case *v1.Route:
			ns.routes = append(ns.routes, o)
		case *v1.ServiceEntry:
			ns.services = append(ns.services, o)
		case *v1.Peer:
			ns.peers = append(ns.peers, o)
		case *v1.RelaySession:
			ns.relays = append(ns.relays, o)
		case *v1.PolicySet:
			ns.policy = o
		}
	}
	for key, c := range containers {
		n := namespaces[c.GetMeta().GetNamespace()]
		if n == nil || (fenced && movable(c)) {
			delete(containers, key)
			continue
		}
		if !c.GetSpec().GetHostNetwork() {
			ns.namespaces[n.GetNamespaceId()] = n
			ns.veths[vethName(runtimeID(c))] = true
		}
	}

	a.mu.Lock()
	a.dataSnapshot = d
	var stopping []*supervisor
	for key, s := range a.sups {
		c := containers[key]
		if c != nil && sameContainer(s.c, c) && sameNamespace(s.ns, namespaces[c.GetMeta().GetNamespace()]) {
			continue
		}
		s.remove()
		stopping = append(stopping, s)
		delete(a.sups, key)
	}
	a.mu.Unlock()
	// A replaced container is fully gone before its successor starts: they
	// share the runtime ID and the interface.
	for _, s := range stopping {
		<-s.done
		os.Remove(a.specPath(s.id))
	}
	a.mu.Lock()
	for key, c := range containers {
		s := a.sups[key]
		if s == nil {
			n := namespaces[c.GetMeta().GetNamespace()]
			if err := a.saveSpec(c, n); err != nil {
				a.log.Warn("save container spec", "container", key, "err", err)
			}
			a.sups[key] = a.newSupervisor(c, n)
			continue
		}
		// Updated Configs and Secrets reach running containers' files.
		if _, _, err := materialize(s.dir(), c, d); err != nil {
			a.log.Warn("update container files", "container", key, "err", err)
		}
	}
	// Containers left from before the restart that nobody wants; the
	// supervisors adopt the others.
	supervised := map[string]bool{}
	for _, s := range a.sups {
		supervised[s.id] = true
	}
	orphans := map[string]runtime.Info{}
	for id, info := range a.existing {
		if !supervised[id] {
			orphans[id] = info
			delete(a.existing, id)
		}
	}
	a.mu.Unlock()
	for id, info := range orphans {
		a.removeOrphan(id, info)
	}
	if network {
		if err := a.net.apply(ns); err != nil {
			a.log.Warn("network", "err", err)
		}
	}
}

// sameContainer reports whether a running container still matches its
// desired version; anything else recreates it.
func sameContainer(old, new *v1.Container) bool {
	return proto.Equal(old.GetSpec(), new.GetSpec()) &&
		old.GetStatus().GetIpv4() == new.GetStatus().GetIpv4() && old.GetStatus().GetIpv6() == new.GetStatus().GetIpv6()
}

// sameNamespace reports whether a namespace change leaves its containers
// as they are: labels or egress do not need a new container.
func sameNamespace(old, new *v1.Namespace) bool {
	return old.GetNamespaceId() == new.GetNamespaceId() && datapath.DomainID(old) == datapath.DomainID(new) &&
		old.GetRuntimeClass() == new.GetRuntimeClass()
}

func (a *Agent) removeOrphan(id string, info runtime.Info) {
	ctx := context.WithoutCancel(a.ctx)
	err := errors.Join(
		a.rt.Stop(ctx, id, stopGrace),
		a.rt.Delete(ctx, id),
		a.net.cgroup(info.CgroupID, 0, nil),
		a.net.detach(id),
		os.RemoveAll(filepath.Join(a.cfg.RunDir, "containers", id)),
	)
	os.Remove(a.specPath(id))
	if err != nil {
		a.log.Warn("remove unknown container", "container", id, "err", err)
		return
	}
	a.log.Info("removed unknown container", "container", id)
}

// dataFor returns the Configs and Secrets of the last sync.
func (a *Agent) dataFor() data {
	a.mu.Lock()
	defer a.mu.Unlock()
	return a.dataSnapshot
}

// dispatchExits hands exit events to supervisors. When the subscription
// breaks, it subscribes again and reports every stopped container, since
// events may have been lost in between; supervisors ignore exits from
// before their task started.
func (a *Agent) dispatchExits(ctx context.Context, exits <-chan runtime.Exit) {
	for {
		for e := range exits {
			a.exit(e)
		}
		if !sleep(ctx, time.Second) {
			return
		}
		exits = a.rt.Exits(ctx)
		infos, err := a.rt.List(ctx)
		if err != nil {
			continue
		}
		for _, info := range infos {
			if !info.Running {
				a.exit(runtime.Exit{ID: info.ID, Code: info.ExitCode, At: info.FinishedAt})
			}
		}
	}
}

func (a *Agent) exit(e runtime.Exit) {
	a.mu.Lock()
	defer a.mu.Unlock()
	for _, s := range a.sups {
		if s.id == e.ID {
			select {
			case s.exits <- e:
			default:
			}
			return
		}
	}
}

// event reports something that happened to a container.
func (a *Agent) event(c *v1.Container, typ, reason, msg string) {
	now := timestamppb.Now()
	a.send(&v1.AgentMessage{Msg: &v1.AgentMessage_Event{Event: &v1.Event{
		Meta: &v1.Meta{Namespace: c.GetMeta().GetNamespace()}, Type: typ, Reason: reason,
		Object: "container/" + c.GetMeta().GetName(), Message: msg, Count: 1, Node: a.node, FirstTime: now, LastTime: now,
	}}})
}

// The spec of every container is saved, so an agent that restarts while
// the Manager is unreachable still supervises what runs.
func (a *Agent) specPath(id string) string {
	return filepath.Join(a.cfg.StateDir, "containers", id+".json")
}

type savedSpec struct {
	Container json.RawMessage `json:"container"`
	Namespace json.RawMessage `json:"namespace"`
}

func (a *Agent) saveSpec(c *v1.Container, ns *v1.Namespace) error {
	cj, err1 := protojson.Marshal(c)
	nj, err2 := protojson.Marshal(ns)
	if err := errors.Join(err1, err2); err != nil {
		return err
	}
	b, err := json.Marshal(savedSpec{Container: cj, Namespace: nj})
	if err != nil {
		return err
	}
	p := a.specPath(runtimeID(c))
	if err := os.MkdirAll(filepath.Dir(p), 0o700); err != nil {
		return err
	}
	tmp := p + ".tmp"
	if err := os.WriteFile(tmp, b, 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, p)
}

func (a *Agent) loadSpec(id string) (*v1.Container, *v1.Namespace, error) {
	b, err := os.ReadFile(a.specPath(id))
	if err != nil {
		return nil, nil, err
	}
	var s savedSpec
	if err := json.Unmarshal(b, &s); err != nil {
		return nil, nil, err
	}
	c, ns := &v1.Container{}, &v1.Namespace{}
	if err := errors.Join(protojson.Unmarshal(s.Container, c), protojson.Unmarshal(s.Namespace, ns)); err != nil {
		return nil, nil, err
	}
	if runtimeID(c) != id {
		return nil, nil, fmt.Errorf("spec %s names another container", id)
	}
	return c, ns, nil
}
