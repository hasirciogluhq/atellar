//! Storage interface of the Hub and the Manager: one table per kind with typed
//! columns for the fields lists filter on, plus a few non-CRUD primitives
//! (counters, keys with expiry, leases, audit log, flows). `Memory` and
//! `Postgres` implement it and pass the same conformance suite.

mod kind;
mod memory;
mod postgres;
mod watch;

use std::collections::{BTreeMap, HashMap};
use std::hash::BuildHasher;
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use atellar_api::v1;
use atellar_events::Subscription;
use connectrpc::{ConnectError, ErrorCode};

pub use kind::{AnyObject, Kind, Object};
pub use memory::Memory;
pub use postgres::Postgres;
pub use watch::watch;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not found")]
    NotFound,
    /// The name is taken in this namespace.
    #[error("already exists")]
    Exists,
    /// Update with a stale resource version.
    #[error("resource version conflict")]
    Conflict,
    /// The storage backend failed.
    #[error(transparent)]
    Backend(#[from] anyhow::Error),
}

/// What the API answers when the store fails.
impl From<Error> for ConnectError {
    fn from(e: Error) -> Self {
        let code = match e {
            Error::NotFound => ErrorCode::NotFound,
            Error::Exists => ErrorCode::AlreadyExists,
            Error::Conflict => ErrorCode::Aborted,
            Error::Backend(_) => ErrorCode::Internal,
        };
        ConnectError::new(code, format!("{e:#}"))
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Applies to [`Store::list_audit`] and [`Store::list_flows`] without a limit.
pub const DEFAULT_LIMIT: usize = 100;

/// Filters a list or watch. Empty fields match everything.
#[derive(Clone, Debug, Default)]
pub struct ListOptions {
    pub namespace: String,
    pub selector: BTreeMap<String, String>,
    /// Exact values of typed columns.
    pub fields: Vec<(&'static str, String)>,
}

impl ListOptions {
    pub fn namespace(namespace: impl Into<String>) -> Self {
        Self { namespace: namespace.into(), ..Self::default() }
    }

    pub fn field(column: &'static str, value: impl Into<String>) -> Self {
        Self::default().and_field(column, value)
    }

    pub fn and_field(mut self, column: &'static str, value: impl Into<String>) -> Self {
        self.fields.push((column, value.into()));
        self
    }

    pub fn matches(&self, obj: &AnyObject) -> bool {
        let meta = obj.meta();
        if (!self.namespace.is_empty() && meta.namespace != self.namespace) || !matches(&self.selector, &meta.labels) {
            return false;
        }
        if self.fields.is_empty() {
            return true;
        }
        let (columns, values) = (obj.kind().columns(), obj.columns());
        self.fields.iter().all(|(col, want)| columns.iter().position(|c| c == col).is_some_and(|i| values[i] == *want))
    }
}

/// One change of one object. A watch also sends `Synced`, without an object,
/// once it has sent every existing one.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub kind: Kind,
    pub ty: v1::EventType,
    pub object: Option<AnyObject>,
}

/// Implemented by `Memory` and `Postgres`.
#[async_trait]
pub trait Store: Send + Sync + 'static {
    async fn get(&self, kind: Kind, namespace: &str, name: &str) -> Result<AnyObject>;
    /// The matching objects ordered by namespace, then name.
    async fn list(&self, kind: Kind, opts: &ListOptions) -> Result<Vec<AnyObject>>;
    /// Sets ID, resource version and timestamps. A non-empty `request_id` that
    /// was used before returns the object it created.
    async fn create(&self, obj: AnyObject, request_id: &str) -> Result<AnyObject>;
    /// Replaces the object if its resource version is current; a zero resource
    /// version skips the check.
    async fn update(&self, obj: AnyObject) -> Result<AnyObject>;
    /// Returns the deleted object with a new resource version, so watchers
    /// order it after earlier writes.
    async fn delete(&self, kind: Kind, namespace: &str, name: &str) -> Result<AnyObject>;
    /// Receives every later write of every kind, also writes made by other
    /// processes sharing the same database.
    fn subscribe(&self) -> Subscription<Event>;

    /// The next value of a counter that never repeats (starts at 1).
    async fn next(&self, counter: &str) -> Result<i64>;
    /// Stores a value until `ttl` passes (`None` = forever).
    async fn set_key(&self, key: &str, value: &[u8], ttl: Option<Duration>) -> Result<()>;
    async fn list_keys(&self, prefix: &str) -> Result<BTreeMap<String, Vec<u8>>>;
    async fn delete_key(&self, key: &str) -> Result<()>;
    /// Takes or renews a lease and returns its current holder.
    async fn acquire_lease(&self, name: &str, holder: &str, ttl: Duration) -> Result<String>;

    async fn append_audit(&self, entry: v1::AuditEntry) -> Result<()>;
    /// The newest entries first; a zero limit means [`DEFAULT_LIMIT`], an
    /// empty subject every subject.
    async fn list_audit(&self, subject: &str, limit: usize) -> Result<Vec<v1::AuditEntry>>;
    /// Keeps flows for an hour.
    async fn append_flows(&self, flows: Vec<v1::Flow>) -> Result<()>;
    /// The newest flows first; a zero limit means [`DEFAULT_LIMIT`].
    async fn list_flows(&self, req: &v1::FlowsRequest) -> Result<Vec<v1::Flow>>;

    /// Ends every subscription.
    fn close(&self);
}

/// The typed view of one kind.
pub struct Table<T> {
    store: Arc<dyn Store>,
    kind: PhantomData<fn() -> T>,
}

impl<T: Object> Table<T> {
    pub fn new(store: Arc<dyn Store>) -> Self {
        Self { store, kind: PhantomData }
    }

    pub async fn get(&self, namespace: &str, name: &str) -> Result<Arc<T>> {
        Ok(typed(self.store.get(T::KIND, namespace, name).await?))
    }

    /// Like [`Table::get`], with `None` for a missing object.
    pub async fn find(&self, namespace: &str, name: &str) -> Result<Option<Arc<T>>> {
        match self.get(namespace, name).await {
            Err(Error::NotFound) => Ok(None),
            r => r.map(Some),
        }
    }

    pub async fn list(&self, opts: &ListOptions) -> Result<Vec<Arc<T>>> {
        Ok(self.store.list(T::KIND, opts).await?.into_iter().map(typed).collect())
    }

    pub async fn create(&self, obj: T, request_id: &str) -> Result<Arc<T>> {
        Ok(typed(self.store.create(obj.into(), request_id).await?))
    }

    pub async fn update(&self, obj: T) -> Result<Arc<T>> {
        Ok(typed(self.store.update(obj.into()).await?))
    }

    pub async fn delete(&self, namespace: &str, name: &str) -> Result<Arc<T>> {
        Ok(typed(self.store.delete(T::KIND, namespace, name).await?))
    }

    /// Reads an object, applies `f` and writes it back, retrying on conflicts.
    /// `f` returning false skips the write.
    pub async fn mutate(&self, namespace: &str, name: &str, mut f: impl FnMut(&mut T) -> bool) -> Result<Arc<T>> {
        loop {
            let old = self.get(namespace, name).await?;
            let mut new = T::clone(&old);
            if !f(&mut new) {
                return Ok(old);
            }
            match self.update(new).await {
                Err(Error::Conflict) => continue,
                r => return r,
            }
        }
    }
}

fn typed<T: Object>(any: AnyObject) -> Arc<T> {
    T::from_any(any).expect("a store returns objects of the kind it was asked for")
}

/// `<prefix>_` followed by 16 random characters.
pub fn new_id(prefix: &str) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let random: [u8; 16] = rand::random();
    let id: String = random.iter().map(|b| ALPHABET[(b & 31) as usize] as char).collect();
    format!("{prefix}_{id}")
}

/// Whether `labels` contain every pair of `selector`.
pub fn matches<'a, S: BuildHasher>(
    selector: impl IntoIterator<Item = (&'a String, &'a String)>,
    labels: &HashMap<String, String, S>,
) -> bool {
    selector.into_iter().all(|(k, v)| labels.get(k) == Some(v))
}

/// Parses `a=b,c=d`.
pub fn parse_selector(s: &str) -> Result<BTreeMap<String, String>, String> {
    s.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| match part.split_once('=') {
            Some((k, v)) if !k.trim().is_empty() => Ok((k.trim().to_owned(), v.trim().to_owned())),
            _ => Err(format!("invalid selector {part:?}: want key=value")),
        })
        .collect()
}

/// Whether a flow matches the request's filters.
pub fn flow_matches(f: &v1::Flow, req: &v1::FlowsRequest) -> bool {
    (req.namespace.is_empty() || f.namespace == req.namespace)
        && (req.container.is_empty() || f.container == req.container)
        && (req.node.is_empty() || f.node == req.node)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectors() {
        let map = |pairs: &[(&str, &str)]| {
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<BTreeMap<_, _>>()
        };
        for (s, want) in [
            ("", Some(map(&[]))),
            ("a=b", Some(map(&[("a", "b")]))),
            (" a = b , c= ,", Some(map(&[("a", "b"), ("c", "")]))),
            ("a", None),
            ("=b", None),
        ] {
            assert_eq!(parse_selector(s).ok(), want, "{s:?}");
        }
    }

    #[test]
    fn ids_are_unique() {
        let (a, b) = (new_id("ctr"), new_id("ctr"));
        assert!(a.starts_with("ctr_") && a.len() == 20, "{a}");
        assert_ne!(a, b);
    }

    #[test]
    fn json_of_newer_versions() {
        let json = r#"{"meta": {"name": "a", "new": 1}, "status": {"node": "w1", "phase": "CONTAINER_PHASE_NEW"}}"#;
        let obj = Kind::Containers.from_json(json).unwrap();
        assert_eq!(obj.meta().name, "a");
        assert_eq!(obj.columns(), ["", "w1", "", "unspecified"]);
    }

    #[test]
    fn typed_columns_and_json() {
        let c = v1::Container {
            meta: v1::Meta { name: "a".into(), namespace: "n".into(), ..Default::default() }.into(),
            status: v1::ContainerStatus {
                node: "w1".into(),
                phase: v1::ContainerPhase::Running.into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };
        let any = AnyObject::from(c);
        assert_eq!(any.columns(), ["", "w1", "", "running"]);
        assert_eq!(any.columns().len(), any.kind().columns().len());
        for (opts, want) in [
            (ListOptions::namespace("n"), true),
            (ListOptions::namespace("m"), false),
            (ListOptions::field("node", "w1").and_field("phase", "running"), true),
            (ListOptions::field("node", "w2"), false),
            (ListOptions::field("unknown", ""), false),
        ] {
            assert_eq!(opts.matches(&any), want, "{opts:?}");
        }
        assert_eq!(Kind::Containers.from_json(&serde_json::to_string(&any).unwrap()).unwrap(), any);
    }
}
