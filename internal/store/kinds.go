package store

import (
	"strconv"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

// kind builds a Kind for T with typed columns extracted by values.
func kind[T Object](table, prefix string, namespaced bool, columns []string, values func(T) []string) *Kind {
	k := &Kind{Table: table, Prefix: prefix, Namespaced: namespaced, Columns: columns}
	k.New = func() Object { var t T; return t.ProtoReflect().Type().New().Interface().(T) }
	k.Values = func(o Object) []string {
		if values == nil {
			return nil
		}
		return values(o.(T))
	}
	return k
}

var (
	Namespaces = kind("namespaces", "ns", false, []string{"network_type", "namespace_id"},
		func(n *v1.Namespace) []string {
			return []string{EnumName(n.GetNetworkType()), strconv.FormatUint(uint64(n.GetNamespaceId()), 10)}
		})
	Clusters = kind[*v1.Cluster]("clusters", "cl", false, nil, nil)
	Nodes    = kind("nodes", "node", false, []string{"cluster", "state"},
		func(n *v1.Node) []string { return []string{n.GetCluster(), EnumName(n.GetStatus().GetState())} })
	Containers = kind("containers", "ctr", true, []string{"cluster", "node", "owner", "phase"},
		func(c *v1.Container) []string {
			s := c.GetStatus()
			return []string{s.GetCluster(), s.GetNode(), c.GetOwner(), EnumName(s.GetPhase())}
		})
	Deployments = kind("deployments", "dep", true, []string{"cluster"},
		func(d *v1.Deployment) []string { return []string{d.GetStatus().GetCluster()} })
	DaemonSets = kind[*v1.DaemonSet]("daemon_sets", "ds", true, nil, nil)
	Jobs       = kind("jobs", "job", true, []string{"cluster", "owner", "phase"},
		func(j *v1.Job) []string {
			return []string{j.GetStatus().GetCluster(), j.GetOwner(), EnumName(j.GetStatus().GetPhase())}
		})
	CronJobs = kind("cron_jobs", "cj", true, []string{"cluster"},
		func(c *v1.CronJob) []string { return []string{c.GetStatus().GetCluster()} })
	Services = kind("services", "svc", true, []string{"mode"},
		func(s *v1.Service) []string { return []string{EnumName(s.GetMode())} })
	Ingresses = kind("ingresses", "ing", true, []string{"protocol", "host"},
		func(i *v1.Ingress) []string { return []string{EnumName(i.GetProtocol()), i.GetHost()} })
	NetworkPolicies = kind[*v1.NetworkPolicy]("network_policies", "np", true, nil, nil)
	Configs         = kind[*v1.Config]("configs", "cfg", true, nil, nil)
	Secrets         = kind[*v1.Secret]("secrets", "sec", true, nil, nil)
	Users           = kind[*v1.User]("users", "usr", false, nil, nil)
	// ApiKeys are named by the SHA-256 hex of their secret.
	ApiKeys = kind("api_keys", "key", false, []string{"subject_type", "subject"},
		func(k *v1.ApiKey) []string { return []string{EnumName(k.GetSubjectType()), k.GetSubject()} })
	Roles        = kind[*v1.Role]("roles", "role", false, nil, nil)
	RoleBindings = kind("role_bindings", "rb", false, []string{"subject_type", "subject", "role"},
		func(b *v1.RoleBinding) []string {
			return []string{EnumName(b.GetSubjectType()), b.GetSubject(), b.GetRole()}
		})
	// JoinTokens are named by the SHA-256 hex of their secret.
	JoinTokens = kind("join_tokens", "jt", false, []string{"kind", "cluster"},
		func(t *v1.JoinToken) []string { return []string{EnumName(t.GetKind()), t.GetCluster()} })
	// IPBlocks are named by their CIDR.
	IPBlocks = kind("ip_blocks", "blk", false, []string{"cluster", "namespace_id"},
		func(b *v1.IPBlock) []string {
			return []string{b.GetCluster(), strconv.FormatUint(uint64(b.GetNamespaceId()), 10)}
		})
	Events = kind("events", "evt", true, []string{"object", "cluster"},
		func(e *v1.Event) []string { return []string{e.GetObject(), e.GetCluster()} })
	Segments = kind("segments", "seg", false, []string{"cluster"},
		func(s *v1.Segment) []string { return []string{s.GetCluster()} })
	// Paths are named "<node_a>--<node_b>" with node_a < node_b.
	Paths = kind("paths", "path", false, []string{"node_a", "node_b"},
		func(p *v1.Path) []string { return []string{p.GetNodeA(), p.GetNodeB()} })
)

// Kinds lists every kind; postgres creates a table for each.
var Kinds = []*Kind{
	Namespaces, Clusters, Nodes, Containers, Deployments, DaemonSets, Jobs, CronJobs,
	Services, Ingresses, NetworkPolicies, Configs, Secrets, Users, ApiKeys, Roles,
	RoleBindings, JoinTokens, IPBlocks, Events, Segments, Paths,
}
