package hub

import "net/http"

// mountKinds serves the standard methods of every kind.
func (h *Hub) mountKinds(mux *http.ServeMux) {
	h.namespaces().mount(h, mux)
	h.clusters().mount(h, mux)
	h.nodes().mount(h, mux)
	h.containers().mount(h, mux)
	h.deployments().mount(h, mux)
	h.daemonSets().mount(h, mux)
	h.jobs().mount(h, mux)
	h.cronJobs().mount(h, mux)
	h.services().mount(h, mux)
	h.ingresses().mount(h, mux)
	h.networkPolicies().mount(h, mux)
	h.configs().mount(h, mux)
	h.secrets().mount(h, mux)
	h.users().mount(h, mux)
	h.apiKeys().mount(h, mux)
	h.roles().mount(h, mux)
	h.roleBindings().mount(h, mux)
	h.joinTokens().mount(h, mux)
	h.events().mount(h, mux)
	h.segments().mount(h, mux)
	h.paths().mount(h, mux)
}

// mountSpecial serves the methods outside the standard set.
func (h *Hub) mountSpecial(mux *http.ServeMux) {
	h.mountRollback(mux)
	h.mountApiKeys(mux)
	h.mountJoinTokens(mux)
	h.mountAudit(mux)
	h.mountFlows(mux)
	h.mountLogs(mux)
	h.mountHubService(mux)
}
