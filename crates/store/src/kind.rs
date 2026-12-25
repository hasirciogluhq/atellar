use std::sync::Arc;

use atellar_api::{Message, enum_name, v1};
use buffa::json::{JsonParseOptions, with_json_parse_options};
use serde::de::DeserializeOwned;
use serde::{Serialize, Serializer};

/// A stored API object of one kind.
pub trait Object: Message + Clone + PartialEq + Send + Sync + Into<AnyObject> + 'static {
    const KIND: Kind;

    fn meta(&self) -> &v1::Meta;
    fn meta_mut(&mut self) -> &mut v1::Meta;
    /// The object if `any` is of this kind.
    fn from_any(any: AnyObject) -> Option<Arc<Self>>;
}

/// Decodes protojson. Fields and enum values this version does not know come
/// from a newer replica during a rolling upgrade and are ignored.
pub(crate) fn from_json<T: DeserializeOwned>(json: &str) -> serde_json::Result<T> {
    with_json_parse_options(&JsonParseOptions::new().ignore_unknown_enum_values(true), || serde_json::from_str(json))
}

/// Declares the kinds: `Variant: Message, table, ID prefix, namespaced,
/// typed columns besides the common ones`.
macro_rules! kinds {
    ($($kind:ident: $msg:ident, $table:literal, $prefix:literal, $namespaced:literal, |$o:ident| {$($col:literal: $value:expr),*};)*) => {
        /// A stored kind; postgres has one table for each.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Kind { $($kind),* }

        impl Kind {
            pub const ALL: &'static [Kind] = &[$(Kind::$kind),*];

            pub fn table(self) -> &'static str {
                match self { $(Kind::$kind => $table),* }
            }

            /// The prefix of generated IDs.
            pub fn prefix(self) -> &'static str {
                match self { $(Kind::$kind => $prefix),* }
            }

            pub fn namespaced(self) -> bool {
                match self { $(Kind::$kind => $namespaced),* }
            }

            /// Typed columns besides the common ones (id, namespace, name,
            /// labels, annotations, resource_version, timestamps).
            pub fn columns(self) -> &'static [&'static str] {
                match self { $(Kind::$kind => &[$($col),*]),* }
            }

            /// Decodes the protojson of an object of this kind.
            pub fn from_json(self, json: &str) -> serde_json::Result<AnyObject> {
                Ok(match self {
                    $(Kind::$kind => AnyObject::$kind(Arc::new(from_json(json)?)),)*
                })
            }
        }

        /// An object of any kind, cheap to clone.
        #[derive(Clone, Debug, PartialEq)]
        pub enum AnyObject { $($kind(Arc<v1::$msg>)),* }

        impl AnyObject {
            pub fn kind(&self) -> Kind {
                match self { $(AnyObject::$kind(_) => Kind::$kind),* }
            }

            pub fn meta(&self) -> &v1::Meta {
                match self { $(AnyObject::$kind(o) => &o.meta),* }
            }

            pub fn meta_mut(&mut self) -> &mut v1::Meta {
                match self { $(AnyObject::$kind(o) => Arc::make_mut(o).meta.get_or_insert_default()),* }
            }

            /// The values of [`Kind::columns`], in the same order.
            pub fn columns(&self) -> Vec<String> {
                match self { $(AnyObject::$kind($o) => vec![$($value),*]),* }
            }
        }

        /// Serializes to the protojson of the object.
        impl Serialize for AnyObject {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                match self { $(AnyObject::$kind(o) => o.serialize(s)),* }
            }
        }

        $(
            impl Object for v1::$msg {
                const KIND: Kind = Kind::$kind;

                fn meta(&self) -> &v1::Meta { &self.meta }
                fn meta_mut(&mut self) -> &mut v1::Meta { self.meta.get_or_insert_default() }
                fn from_any(any: AnyObject) -> Option<Arc<Self>> {
                    match any { AnyObject::$kind(o) => Some(o), _ => None }
                }
            }

            impl From<v1::$msg> for AnyObject {
                fn from(o: v1::$msg) -> Self { AnyObject::$kind(Arc::new(o)) }
            }
        )*
    };
}

kinds! {
    // Named "<kind>/<name>". First, so a namespace is deleted with its objects
    // gone before what they own, which would otherwise be created again.
    Objects: CustomObject, "objects", "obj", true, |o| {"kind": o.kind.clone()};
    Kinds: CustomKind, "kinds", "kind", false, |_o| {};
    Namespaces: Namespace, "namespaces", "ns", false,
        |n| {"network_type": enum_name(n.network_type), "namespace_id": n.namespace_id.to_string()};
    Clusters: Cluster, "clusters", "cl", false, |_o| {};
    Nodes: Node, "nodes", "node", false, |n| {"cluster": n.cluster.clone(), "state": enum_name(n.status.state)};
    Containers: Container, "containers", "ctr", true, |c| {
        "cluster": c.status.cluster.clone(), "node": c.status.node.clone(), "owner": c.owner.clone(),
        "phase": enum_name(c.status.phase)
    };
    Deployments: Deployment, "deployments", "dep", true, |d| {"cluster": d.status.cluster.clone()};
    DaemonSets: DaemonSet, "daemon_sets", "ds", true, |_o| {};
    Jobs: Job, "jobs", "job", true,
        |j| {"cluster": j.status.cluster.clone(), "owner": j.owner.clone(), "phase": enum_name(j.status.phase)};
    CronJobs: CronJob, "cron_jobs", "cj", true, |c| {"cluster": c.status.cluster.clone()};
    Services: Service, "services", "svc", true, |s| {"mode": enum_name(s.mode)};
    Ingresses: Ingress, "ingresses", "ing", true, |i| {"protocol": enum_name(i.protocol), "host": i.host.clone()};
    NetworkPolicies: NetworkPolicy, "network_policies", "np", true, |_o| {};
    AccessGrants: AccessGrant, "access_grants", "ag", true, |g| {"from_namespace": g.from_namespace.clone()};
    Configs: Config, "configs", "cfg", true, |_o| {};
    Secrets: Secret, "secrets", "sec", true, |_o| {};
    Users: User, "users", "usr", false, |_o| {};
    // Named by the SHA-256 hex of their secret.
    ApiKeys: ApiKey, "api_keys", "key", false,
        |k| {"subject_type": enum_name(k.subject_type), "subject": k.subject.clone()};
    Roles: Role, "roles", "role", false, |_o| {};
    RoleBindings: RoleBinding, "role_bindings", "rb", false,
        |b| {"subject_type": enum_name(b.subject_type), "subject": b.subject.clone(), "role": b.role.clone()};
    // Named by the SHA-256 hex of their secret.
    JoinTokens: JoinToken, "join_tokens", "jt", false,
        |t| {"kind": enum_name(t.kind), "cluster": t.cluster.clone()};
    // Named by their CIDR.
    IpBlocks: IPBlock, "ip_blocks", "blk", false,
        |b| {"cluster": b.cluster.clone(), "namespace_id": b.namespace_id.to_string()};
    Events: Event, "events", "evt", true, |e| {"object": e.object.clone(), "cluster": e.cluster.clone()};
    Segments: Segment, "segments", "seg", false, |s| {"cluster": s.cluster.clone()};
    // Named "<node_a>--<node_b>" with node_a < node_b.
    Paths: Path, "paths", "path", false, |p| {"node_a": p.node_a.clone(), "node_b": p.node_b.clone()};
}
