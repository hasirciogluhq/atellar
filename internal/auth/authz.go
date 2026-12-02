package auth

import (
	"slices"
	"strings"
)

// Action is "<kind>.<verb>" for API kinds, or one of the internal actions.
type Action string

// Verbs of the kind actions.
const (
	Read  = "read"
	Write = "write"
)

// Internal actions, granted only to fixed principals.
const (
	ManagerSync  Action = "cluster.manager"
	NodeSync     Action = "cluster.node"
	WorkloadDNS  Action = "workload.dns"
	WorkloadEdge Action = "workload.ingress"
)

// SystemNamespace holds the system workloads; only its containers may use
// host access, and only its DaemonSets get workload tokens.
const SystemNamespace = "atellar-system"

// Scopes of fixed principals.
var (
	AdminScopes   = []string{"admin"}
	ManagerScopes = []string{string(ManagerSync)}
	NodeScopes    = []string{string(NodeSync)}
)

// WorkloadScopes are the scopes of each system workload.
var WorkloadScopes = map[string][]string{
	"dns":     {string(WorkloadDNS)},
	"ingress": {string(WorkloadEdge)},
}

// groups bundle kinds under one scope prefix.
var groups = map[string][]string{
	"workloads": {"containers", "deployments", "daemon_sets", "jobs", "cron_jobs"},
	"network":   {"services", "ingresses", "network_policies"},
}

// kinds that "read" does not cover.
var sensitive = []string{"secrets", "api_keys"}

// Kinds are the tables whose actions exist; read-only views count as kinds too.
var Kinds = []string{
	"namespaces", "clusters", "nodes", "containers", "deployments", "daemon_sets", "jobs",
	"cron_jobs", "services", "ingresses", "network_policies", "configs", "secrets", "users",
	"api_keys", "roles", "role_bindings", "join_tokens", "events", "segments", "paths",
	"flows", "audit",
}

// Grants maps every action to the scopes that allow it.
var Grants = buildGrants()

func buildGrants() map[Action][]string {
	g := map[Action][]string{}
	for _, k := range Kinds {
		for _, verb := range []string{Read, Write} {
			scopes := []string{"admin", k + ":" + verb}
			if verb == Read {
				scopes = append(scopes, k+":"+Write)
				if !slices.Contains(sensitive, k) {
					scopes = append(scopes, "read")
				}
			}
			for name, members := range groups {
				if slices.Contains(members, k) {
					scopes = append(scopes, name+":"+verb)
					if verb == Read {
						scopes = append(scopes, name+":"+Write)
					}
				}
			}
			g[Action(k+"."+verb)] = scopes
		}
	}
	for _, a := range []Action{ManagerSync, NodeSync, WorkloadDNS, WorkloadEdge} {
		g[a] = []string{string(a)}
	}
	return g
}

// Allows reports whether any of scopes grants the action. Unknown actions are denied.
func Allows(scopes []string, a Action) bool {
	for _, s := range Grants[a] {
		if slices.Contains(scopes, s) {
			return true
		}
	}
	return false
}

// KindAction is the action for a verb on a kind.
func KindAction(kind, verb string) Action { return Action(kind + "." + verb) }

// BuiltinRoles are seeded by the Hub and cannot be changed.
var BuiltinRoles = map[string][]string{
	"admin":    {"admin"},
	"viewer":   {"read"},
	"deployer": {"read", "workloads:write", "network:write", "configs:write", "secrets:write"},
}

// ValidScope reports whether a scope can appear in a custom role.
func ValidScope(s string) bool {
	if s == "admin" || s == "read" {
		return true
	}
	kind, verb, ok := strings.Cut(s, ":")
	if !ok || (verb != Read && verb != Write) {
		return false
	}
	_, isGroup := groups[kind]
	return isGroup || slices.Contains(Kinds, kind)
}
