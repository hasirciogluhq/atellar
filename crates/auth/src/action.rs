/// Holds the system workloads; only its containers may use host access, and
/// only its DaemonSets get workload tokens.
pub const SYSTEM_NAMESPACE: &str = "atellar-system";

/// What a caller wants to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action<'a> {
    /// A verb on an API kind, named by its table.
    Kind(&'a str, Verb),
    /// The Manager's stream to the Hub.
    ManagerSync,
    /// An agent's stream to its Manager.
    NodeSync,
    /// The DNS workload's stream to its Manager.
    WorkloadDns,
    /// The ingress workload's stream to its Manager and its tunnels to nodes.
    WorkloadIngress,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    Read,
    Write,
}

impl Verb {
    pub fn as_str(self) -> &'static str {
        match self {
            Verb::Read => "read",
            Verb::Write => "write",
        }
    }
}

// Scopes of fixed principals.
pub const ADMIN_SCOPES: &[&str] = &["admin"];
pub const MANAGER_SCOPES: &[&str] = &["cluster.manager"];
pub const NODE_SCOPES: &[&str] = &["cluster.node"];

/// The scopes of a system workload; `None` when there is no such workload.
pub fn workload_scopes(name: &str) -> Option<&'static [&'static str]> {
    match name {
        "dns" => Some(&["workload.dns"]),
        "ingress" => Some(&["workload.ingress"]),
        _ => None,
    }
}

/// The roles the Hub seeds with their scopes; they cannot be changed.
pub const BUILTIN_ROLES: &[(&str, &[&str])] = &[
    ("admin", &["admin"]),
    ("deployer", &["read", "workloads:write", "network:write", "configs:write", "secrets:write", "objects:write"]),
    ("viewer", &["read"]),
];

/// Kinds bundled under one scope prefix. `access_grants` and `public_ports` are
/// in none: a grant opens an isolated namespace and a public port a node to the
/// internet, which takes scopes of their own.
const GROUPS: &[(&str, &[&str])] = &[
    ("workloads", &["containers", "deployments", "daemon_sets", "jobs", "cron_jobs"]),
    ("network", &["services", "ingresses", "network_policies"]),
];

/// The kinds that the `read` scope does not cover.
const SENSITIVE: &[&str] = &["secrets", "api_keys"];

/// The tables whose actions exist; read-only views count as kinds too, and so do
/// the public ports a namespace may open, which not all who write it decide. The
/// objects of one custom kind are `objects/<kind>`.
const KINDS: &[&str] = &[
    "namespaces",
    "public_ports",
    "clusters",
    "nodes",
    "containers",
    "deployments",
    "daemon_sets",
    "jobs",
    "cron_jobs",
    "services",
    "ingresses",
    "network_policies",
    "access_grants",
    "configs",
    "secrets",
    "kinds",
    "objects",
    "users",
    "api_keys",
    "roles",
    "role_bindings",
    "join_tokens",
    "events",
    "segments",
    "paths",
    "flows",
    "audit",
];

/// Whether any of `scopes` grants the action. Actions on unknown kinds are
/// denied.
pub fn allows<S: AsRef<str>>(scopes: &[S], action: Action<'_>) -> bool {
    scopes.iter().any(|s| grants(s.as_ref(), action))
}

fn grants(scope: &str, action: Action<'_>) -> bool {
    let (kind, verb) = match action {
        Action::Kind(kind, verb) => (kind, verb),
        Action::ManagerSync => return scope == "cluster.manager",
        Action::NodeSync => return scope == "cluster.node",
        Action::WorkloadDns => return scope == "workload.dns",
        Action::WorkloadIngress => return scope == "workload.ingress",
    };
    if !exists(kind) {
        return false;
    }
    match scope.split_once(':') {
        None => scope == "admin" || (scope == "read" && verb == Verb::Read && !SENSITIVE.contains(&kind)),
        // Writing includes reading.
        Some((on, granted)) => {
            (on == kind || group(on).is_some_and(|kinds| kinds.contains(&kind)) || (on == "objects" && custom(kind)))
                && (granted == "write" || granted == verb.as_str())
        }
    }
}

/// Whether `held` allow everything that `scope` grants.
pub fn covers<S: AsRef<str>>(held: &[S], scope: &str) -> bool {
    let on = scope.split_once(':').map_or(scope, |(on, _)| on);
    KINDS.iter().copied().chain(custom(on).then_some(on)).all(|kind| {
        [Verb::Read, Verb::Write].into_iter().all(|verb| {
            let action = Action::Kind(kind, verb);
            !grants(scope, action) || allows(held, action)
        })
    })
}

fn exists(kind: &str) -> bool {
    KINDS.contains(&kind) || custom(kind)
}

fn custom(kind: &str) -> bool {
    kind.strip_prefix("objects/").is_some_and(|name| !name.is_empty())
}

fn group(name: &str) -> Option<&'static [&'static str]> {
    GROUPS.iter().find(|(n, _)| *n == name).map(|(_, kinds)| *kinds)
}

/// Whether a scope can appear in a custom role.
pub fn valid_scope(scope: &str) -> bool {
    match scope.split_once(':') {
        None => scope == "admin" || scope == "read",
        Some((on, verb)) => (exists(on) || group(on).is_some()) && (verb == "read" || verb == "write"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_grant_actions() {
        use Verb::{Read, Write};
        for (scopes, action, want) in [
            (ADMIN_SCOPES, Action::Kind("secrets", Write), true),
            (&["read"], Action::Kind("deployments", Read), true),
            (&["read"], Action::Kind("deployments", Write), false),
            (&["read"], Action::Kind("secrets", Read), false),
            (&["read"], Action::Kind("api_keys", Read), false),
            (&["workloads:write"], Action::Kind("jobs", Write), true),
            (&["workloads:write"], Action::Kind("jobs", Read), true),
            (&["workloads:read"], Action::Kind("jobs", Write), false),
            (&["workloads:write"], Action::Kind("services", Read), false),
            (&["network:write"], Action::Kind("ingresses", Write), true),
            (&["network:write", "workloads:write"], Action::Kind("access_grants", Write), false),
            (&["namespaces:write", "workloads:write"], Action::Kind("public_ports", Write), false),
            (&["read"], Action::Kind("access_grants", Read), true),
            (&["access_grants:write"], Action::Kind("access_grants", Write), true),
            (&["access_grants:write"], Action::Kind("services", Read), false),
            (&["secrets:read"], Action::Kind("secrets", Read), true),
            (&["configs:write"], Action::Kind("configs", Read), true),
            (&["jobs:read", "configs:write"], Action::Kind("configs", Write), true),
            (ADMIN_SCOPES, Action::ManagerSync, false),
            (MANAGER_SCOPES, Action::ManagerSync, true),
            (NODE_SCOPES, Action::ManagerSync, false),
            (NODE_SCOPES, Action::NodeSync, true),
            (workload_scopes("dns").unwrap(), Action::WorkloadDns, true),
            (workload_scopes("dns").unwrap(), Action::WorkloadIngress, false),
            (workload_scopes("ingress").unwrap(), Action::WorkloadIngress, true),
            (&["read"], Action::Kind("objects/postgres", Read), true),
            (&["objects:write"], Action::Kind("objects/postgres", Write), true),
            (&["objects/postgres:write"], Action::Kind("objects/postgres", Read), true),
            (&["objects/postgres:write"], Action::Kind("objects/redis", Read), false),
            (&["objects/postgres:write"], Action::Kind("objects", Read), false),
            (ADMIN_SCOPES, Action::Kind("objects/", Read), false),
            (ADMIN_SCOPES, Action::Kind("unknown", Read), false),
            (&["unknown:write"], Action::Kind("unknown", Read), false),
            (&[], Action::Kind("nodes", Read), false),
        ] {
            assert_eq!(allows(scopes, action), want, "{scopes:?} {action:?}");
        }
    }

    #[test]
    fn scopes_cover_scopes() {
        for (held, scope, want) in [
            (ADMIN_SCOPES, "admin", true),
            (&["read"], "read", true),
            (&["read"], "configs:read", true),
            (&["read"], "secrets:read", false),
            (&["read", "jobs:write"], "jobs:write", true),
            (&["jobs:write"], "workloads:write", false),
            (
                &["containers:write", "deployments:write", "daemon_sets:write", "jobs:write", "cron_jobs:write"],
                "workloads:write",
                true,
            ),
            (&["workloads:write"], "jobs:read", true),
            (&["workloads:write", "secrets:write"], "admin", false),
            (&["objects:write"], "objects/postgres:write", true),
            (&["objects/postgres:write"], "objects:read", false),
            (&["objects/postgres:write"], "objects/redis:read", false),
            (&[], "configs:read", false),
        ] {
            assert_eq!(covers(held, scope), want, "{held:?} {scope}");
        }
    }

    #[test]
    fn scope_names() {
        for (scope, want) in [
            ("admin", true),
            ("read", true),
            ("jobs:write", true),
            ("workloads:read", true),
            ("objects/postgres:read", true),
            ("objects/:read", false),
            ("jobs:delete", false),
            ("nope:read", false),
            ("jobs", false),
            ("cluster.manager", false),
            ("", false),
        ] {
            assert_eq!(valid_scope(scope), want, "{scope:?}");
        }
        let deployer = BUILTIN_ROLES.iter().find(|(name, _)| *name == "deployer").unwrap().1;
        assert!(!covers(deployer, "access_grants:write"));
        assert!(BUILTIN_ROLES.iter().flat_map(|(_, scopes)| *scopes).all(|s| valid_scope(s)));
    }
}
