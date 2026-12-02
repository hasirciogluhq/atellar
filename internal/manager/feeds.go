package manager

import (
	"context"
	"fmt"
	"net/netip"
	"strings"
	"time"

	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/manager/controller"
	"github.com/hasirciogluhq/atellar/internal/network/datapath"
	"github.com/hasirciogluhq/atellar/internal/network/policy"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

// upGrace is how long after start the state stream to the Hub waits for
// all nodes to report, so a Manager restarted on an empty store does not
// make the Hub drop containers it simply has not heard about yet.
const upGrace = 30 * time.Second

// publish puts the cluster's state on the stream to the Hub.
func (m *Manager) publish(st *state) {
	items := map[string]*v1.Resource{}
	for _, n := range st.nodes {
		items[stream.ObjectKey("nodes", n)] = stream.Wrap(&v1.Node{Meta: metaOf(n), Status: n.GetStatus()})
	}
	for _, c := range st.containers {
		items[stream.ObjectKey("containers", c)] = stream.Wrap(c)
	}
	m.mu.Lock()
	for _, s := range m.plan.Segments {
		items[stream.ObjectKey("segments", s)] = stream.Wrap(s)
	}
	for _, p := range m.plan.Paths {
		items[stream.ObjectKey("paths", p)] = stream.Wrap(p)
	}
	reported := 0
	for _, n := range st.nodes {
		if c := m.agents[n.GetMeta().GetName()]; c != nil && c.state.Synced() {
			reported++
		}
	}
	m.mu.Unlock()
	for k, r := range st.statuses {
		items[k] = r
	}
	m.up.Sync("", items)
	if reported == len(st.nodes) || m.now().Sub(m.started) > upGrace {
		m.upReadyOnce.Do(func() { close(m.upReady) })
	}
}

// rebuildFeeds recomputes what every agent and workload gets. Nothing is
// served before the Hub state is complete: until then agents and
// workloads keep running on what they have.
func (m *Manager) rebuildFeeds(ctx context.Context, st *state) {
	m.mu.Lock()
	synced := m.hubSynced
	conns := make([]*agentConn, 0, len(m.agents))
	for _, c := range m.agents {
		conns = append(conns, c)
	}
	workloads := make([]*workloadConn, 0, len(m.workloads))
	for w := range m.workloads {
		workloads = append(workloads, w)
	}
	m.mu.Unlock()
	if !synced {
		return
	}
	st.compiled = policy.Compile(st.v.policies, st.v.namespaceList(), st.policyEndpoints())
	for _, c := range conns {
		if c.state.Synced() {
			c.feed.Sync("", m.agentItems(st, c.node))
			c.readyOnce.Do(func() { close(c.ready) })
		}
	}
	for _, w := range workloads {
		w.feed.Sync("", m.workloadItems(st, w))
		w.readyOnce.Do(func() { close(w.ready) })
	}
}

func (v *view) namespaceList() []*v1.Namespace {
	out := make([]*v1.Namespace, 0, len(v.namespaces))
	for _, ns := range v.namespaces {
		out = append(out, ns)
	}
	return out
}

func (st *state) policyEndpoints() []policy.Endpoint {
	var out []policy.Endpoint
	add := func(ns string, labels map[string]string, node, v4, v6 string) {
		a4, _ := netip.ParseAddr(v4)
		a6, _ := netip.ParseAddr(v6)
		if a4.IsValid() {
			out = append(out, policy.Endpoint{Namespace: ns, Labels: labels, Node: node, IPv4: a4, IPv6: a6})
		}
	}
	for _, c := range st.containers {
		add(c.GetMeta().GetNamespace(), c.GetMeta().GetLabels(), c.GetStatus().GetNode(), c.GetStatus().GetIpv4(), c.GetStatus().GetIpv6())
	}
	for _, e := range st.v.endpoints {
		add(e.GetNamespace(), e.GetLabels(), e.GetNode(), e.GetIpv4(), e.GetIpv6())
	}
	return out
}

// agentItems is the desired state of one node.
func (m *Manager) agentItems(st *state, node string) map[string]*v1.Resource {
	out := map[string]*v1.Resource{}
	put := func(key string, msg proto.Message) { out[key] = stream.Wrap(msg) }
	backbone := map[string]string{}
	for name, n := range st.v.nodes {
		backbone[name] = n.GetStatus().GetBackboneIp()
	}
	put(stream.Key("cluster_config", m.cluster()), &v1.ClusterConfig{Cluster: m.cluster(), BackboneIp: backbone[node]})

	domains := map[uint32]bool{}
	for _, c := range st.containers {
		if c.GetStatus().GetNode() != node {
			continue
		}
		ns := st.v.namespaces[c.GetMeta().GetNamespace()]
		if ns == nil {
			continue
		}
		put(stream.ObjectKey("namespaces", ns), ns)
		if !c.GetSpec().GetHostNetwork() {
			domains[datapath.DomainID(ns)] = true
		}
		put(stream.ObjectKey("containers", c), m.withWorkloadEnv(c, node, backbone[node]))
		for _, ref := range refs(c.GetSpec()) {
			key := c.GetMeta().GetNamespace() + "/" + ref.name
			if ref.secret {
				if s := st.v.secrets[key]; s != nil {
					put(stream.ObjectKey("secrets", s), s)
				}
			} else if cfg := st.v.configs[key]; cfg != nil {
				put(stream.ObjectKey("configs", cfg), cfg)
			}
		}
	}

	m.mu.Lock()
	for _, p := range m.plan.Peers[node] {
		put(stream.Key("peers", p.GetNode()), p)
	}
	for _, r := range m.plan.Relays[node] {
		put(stream.Key("relay_sessions", fmt.Sprint(r.GetPort())), r)
	}
	m.mu.Unlock()

	route := func(ns *v1.Namespace, onNode string, ips ...string) {
		if ns == nil || onNode == node || !domains[datapath.DomainID(ns)] {
			return
		}
		d := datapath.DomainID(ns)
		for _, ip := range ips {
			a, err := netip.ParseAddr(ip)
			if err != nil {
				continue
			}
			p := netip.PrefixFrom(a, a.BitLen())
			put(stream.Key("routes", fmt.Sprintf("%d/%s", d, p)), &v1.Route{
				DomainId: d, Prefix: p.String(), NamespaceId: ns.GetNamespaceId(), NodeBackboneIp: backbone[onNode],
			})
		}
	}
	for _, c := range st.containers {
		route(st.v.namespaces[c.GetMeta().GetNamespace()], c.GetStatus().GetNode(), c.GetStatus().GetIpv4(), c.GetStatus().GetIpv6())
	}
	for _, e := range st.v.endpoints {
		route(st.v.namespaces[e.GetNamespace()], e.GetNode(), e.GetIpv4(), e.GetIpv6())
	}

	for _, svc := range st.v.services {
		ns := st.v.namespaces[svc.GetMeta().GetNamespace()]
		if ns == nil || svc.GetMode() != v1.ServiceMode_SERVICE_MODE_VIP || !domains[datapath.DomainID(ns)] {
			continue
		}
		e := &v1.ServiceEntry{
			Namespace: ns.GetMeta().GetName(), NamespaceId: ns.GetNamespaceId(), Name: svc.GetMeta().GetName(),
			Mode: svc.GetMode(), Ipv4: svc.GetStatus().GetIpv4(), Ipv6: svc.GetStatus().GetIpv6(),
			Ports: svc.GetPorts(), DomainId: datapath.DomainID(ns),
		}
		for _, b := range st.backends(m.cluster(), svc) {
			e.Backends = append(e.Backends, &v1.Backend{Ipv4: b.ipv4, Ipv6: b.ipv6, Local: b.local})
		}
		put(stream.ObjectKey("service_entries", svc), e)
	}
	if domains[datapath.DefaultDomain] {
		put(stream.Key("policy_sets", "default"), st.compiled.Node(node))
	}
	return out
}

type ref struct {
	name   string
	secret bool
}

// refs lists the Configs and Secrets a container spec uses.
func refs(s *v1.ContainerSpec) []ref {
	var out []ref
	add := func(c, sec *v1.KeyRef) {
		if c != nil {
			out = append(out, ref{c.GetName(), false})
		}
		if sec != nil {
			out = append(out, ref{sec.GetName(), true})
		}
	}
	for _, e := range s.GetEnv() {
		add(e.GetConfig(), e.GetSecret())
	}
	for _, mt := range s.GetMounts() {
		add(mt.GetConfig(), mt.GetSecret())
	}
	return out
}

// workloadOf names the system workload a container runs, if any: a
// container of a system DaemonSet named after a known workload.
func workloadOf(c *v1.Container) string {
	kind, name := controller.OwnerName(c.GetOwner())
	if c.GetMeta().GetNamespace() != auth.SystemNamespace || kind != "daemonset" || auth.WorkloadScopes[name] == nil {
		return ""
	}
	return name
}

// withWorkloadEnv gives a system workload container what it needs to dial
// its Manager. The token is stable for a whole period, so the spec does not
// change (and the container is not recreated) on every rebuild.
func (m *Manager) withWorkloadEnv(c *v1.Container, node, backbone string) *v1.Container {
	w := workloadOf(c)
	if w == "" {
		return c
	}
	out := proto.Clone(c).(*v1.Container)
	for _, kv := range [][2]string{
		{"ATELLAR_MANAGER", m.cfg.Advertise},
		{"ATELLAR_TOKEN", auth.WorkloadToken(m.creds.ClusterKey, w, m.cluster(), m.now())},
		{"ATELLAR_CA", m.creds.CAPEM},
		{"ATELLAR_NODE", node},
		{"ATELLAR_BACKBONE_IP", backbone},
	} {
		out.Spec.Env = append(out.Spec.Env, &v1.EnvVar{Name: kv[0], Source: &v1.EnvVar_Value{Value: kv[1]}})
	}
	return out
}

// Workload feed kinds and the workload allowed to subscribe to each.
var workloadKinds = map[string]string{
	"namespaces":      "dns",
	"dns_records":     "dns",
	"ingress_routes":  "ingress",
	"certificates":    "ingress",
	"acme_challenges": "ingress",
}

// workloadItems is what a system workload subscribed to.
func (m *Manager) workloadItems(st *state, w *workloadConn) map[string]*v1.Resource {
	out := map[string]*v1.Resource{}
	put := func(key string, msg proto.Message) { out[key] = stream.Wrap(msg) }
	for _, kind := range w.kinds {
		switch kind {
		case "namespaces":
			for _, ns := range st.v.namespaces {
				put(stream.ObjectKey("namespaces", ns), ns)
			}
		case "dns_records":
			record := func(ns, name string, v4, v6 []string) {
				n := st.v.namespaces[ns]
				if n == nil {
					return
				}
				put(stream.Key("dns_records", ns+"/"+name), &v1.DNSRecord{Namespace: ns, NamespaceId: n.GetNamespaceId(), Name: name, Ipv4: v4, Ipv6: v6})
			}
			for _, c := range st.containers {
				if s := c.GetStatus(); s.GetIpv4() != "" {
					record(c.GetMeta().GetNamespace(), c.GetMeta().GetName(), []string{s.GetIpv4()}, []string{s.GetIpv6()})
				}
			}
			for _, e := range st.v.endpoints {
				record(e.GetNamespace(), e.GetName(), []string{e.GetIpv4()}, []string{e.GetIpv6()})
			}
			for _, svc := range st.v.services {
				var v4, v6 []string
				if svc.GetMode() == v1.ServiceMode_SERVICE_MODE_VIP {
					v4, v6 = []string{svc.GetStatus().GetIpv4()}, []string{svc.GetStatus().GetIpv6()}
				} else {
					for _, b := range st.backends(m.cluster(), svc) {
						v4, v6 = append(v4, b.ipv4), append(v6, b.ipv6)
					}
				}
				record(svc.GetMeta().GetNamespace(), svc.GetMeta().GetName(), v4, v6)
			}
		case "ingress_routes":
			routes := map[string]*v1.IngressRoute{}
			for _, ing := range st.v.ingresses {
				routes[nsName(ing)] = &v1.IngressRoute{
					Name: nsName(ing), Protocol: ing.GetProtocol(), Host: ing.GetHost(), Path: ing.GetPath(), Port: ing.GetPort(),
					ProxyProtocol: ing.GetProxyProtocol(), TimeoutSeconds: ing.GetTimeoutSeconds(),
				}
			}
			for _, b := range m.ingressBackends(st) {
				r := routes[nsName(b.ingress)]
				r.Backends = append(r.Backends, b.backend)
			}
			for name, r := range routes {
				put(stream.Key("ingress_routes", name), r)
			}
		// The Hub keeps ACME state in the system namespace (see hub/acme.go):
		// Secrets "tls-..." hold host certificates, Configs "acme-..."
		// pending challenges.
		case "certificates":
			for _, s := range st.v.secrets {
				if s.GetMeta().GetNamespace() == auth.SystemNamespace && strings.HasPrefix(s.GetMeta().GetName(), "tls-") {
					d := s.GetData()
					put(stream.ObjectKey("certificates", s), &v1.Certificate{Host: string(d["host"]), CertPem: string(d["cert.pem"]), KeyPem: string(d["key.pem"])})
				}
			}
		case "acme_challenges":
			for _, c := range st.v.configs {
				if c.GetMeta().GetNamespace() == auth.SystemNamespace && strings.HasPrefix(c.GetMeta().GetName(), "acme-") {
					d := c.GetData()
					put(stream.ObjectKey("acme_challenges", c), &v1.AcmeChallenge{
						Token: d["token"], KeyAuthorization: d["key_authorization"], Host: d["host"], CertPem: d["cert.pem"], KeyPem: d["key.pem"],
					})
				}
			}
		}
	}
	return out
}
