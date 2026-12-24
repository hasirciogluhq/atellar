use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use atellar_api::v1::{self, EventType};
use atellar_api::{system_time, timestamp};
use atellar_events::{Broker, Subscription};
use tokio::time::Instant;

use crate::{AnyObject, DEFAULT_LIMIT, Error, Event, Kind, ListOptions, Result, Store, flow_matches, new_id};

const FLOW_RETENTION: Duration = Duration::from_secs(3600);
const AUDIT_MAX: usize = 100_000;

/// The in-memory store: used by tests and by a Manager without PostgreSQL,
/// whose state is rebuilt from agent reports on restart.
#[derive(Default)]
pub struct Memory {
    broker: Broker<Event>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    resource_version: i64,
    /// By namespace and name, the order lists return.
    objects: HashMap<Kind, BTreeMap<(String, String), AnyObject>>,
    requests: HashMap<(Kind, String), AnyObject>,
    counters: HashMap<String, i64>,
    keys: BTreeMap<String, Key>,
    leases: HashMap<String, Lease>,
    audit: VecDeque<v1::AuditEntry>,
    flows: VecDeque<v1::Flow>,
}

struct Key {
    value: Vec<u8>,
    expires: Option<Instant>,
}

struct Lease {
    holder: String,
    expires: Instant,
}

impl Memory {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Called with the state locked, so subscribers see writes in order.
    fn publish(&self, ty: EventType, obj: &AnyObject) {
        self.broker.publish(Event { kind: obj.kind(), ty, object: Some(obj.clone()) });
    }
}

impl State {
    fn next_version(&mut self) -> i64 {
        self.resource_version += 1;
        self.resource_version
    }
}

fn key(kind: Kind, namespace: &str, name: &str) -> (String, String) {
    (if kind.namespaced() { namespace.to_owned() } else { String::new() }, name.to_owned())
}

#[async_trait]
impl Store for Memory {
    async fn get(&self, kind: Kind, namespace: &str, name: &str) -> Result<AnyObject> {
        let state = self.state();
        state.objects.get(&kind).and_then(|t| t.get(&key(kind, namespace, name))).cloned().ok_or(Error::NotFound)
    }

    async fn list(&self, kind: Kind, opts: &ListOptions) -> Result<Vec<AnyObject>> {
        let state = self.state();
        Ok(state.objects.get(&kind).into_iter().flat_map(|t| t.values()).filter(|o| opts.matches(o)).cloned().collect())
    }

    async fn create(&self, mut obj: AnyObject, request_id: &str) -> Result<AnyObject> {
        let kind = obj.kind();
        let mut state = self.state();
        let request = (kind, request_id.to_owned());
        if !request_id.is_empty()
            && let Some(created) = state.requests.get(&request)
        {
            return Ok(created.clone());
        }
        let key = key(kind, &obj.meta().namespace, &obj.meta().name);
        if state.objects.get(&kind).is_some_and(|t| t.contains_key(&key)) {
            return Err(Error::Exists);
        }
        let now = timestamp(SystemTime::now());
        let meta = obj.meta_mut();
        meta.namespace.clone_from(&key.0);
        meta.id = new_id(kind.prefix());
        meta.resource_version = state.next_version();
        meta.create_time = now.clone().into();
        meta.update_time = now.into();
        state.objects.entry(kind).or_default().insert(key, obj.clone());
        if !request_id.is_empty() {
            state.requests.insert(request, obj.clone());
        }
        self.publish(EventType::Added, &obj);
        Ok(obj)
    }

    async fn update(&self, mut obj: AnyObject) -> Result<AnyObject> {
        let kind = obj.kind();
        let key = key(kind, &obj.meta().namespace, &obj.meta().name);
        let mut state = self.state();
        let old = state.objects.get(&kind).and_then(|t| t.get(&key)).cloned().ok_or(Error::NotFound)?;
        let (old, meta) = (old.meta(), obj.meta_mut());
        if meta.resource_version != 0 && meta.resource_version != old.resource_version {
            return Err(Error::Conflict);
        }
        meta.namespace.clone_from(&key.0);
        meta.id.clone_from(&old.id);
        meta.resource_version = state.next_version();
        meta.create_time = old.create_time.clone();
        meta.update_time = timestamp(SystemTime::now()).into();
        state.objects.entry(kind).or_default().insert(key, obj.clone());
        self.publish(EventType::Modified, &obj);
        Ok(obj)
    }

    async fn delete(&self, kind: Kind, namespace: &str, name: &str) -> Result<AnyObject> {
        let mut state = self.state();
        let table = state.objects.entry(kind).or_default();
        let mut obj = table.remove(&key(kind, namespace, name)).ok_or(Error::NotFound)?;
        obj.meta_mut().resource_version = state.next_version();
        self.publish(EventType::Deleted, &obj);
        Ok(obj)
    }

    fn subscribe(&self) -> Subscription<Event> {
        self.broker.subscribe()
    }

    async fn next(&self, counter: &str) -> Result<i64> {
        let mut state = self.state();
        let value = state.counters.entry(counter.to_owned()).or_default();
        *value += 1;
        Ok(*value)
    }

    async fn set_key(&self, key: &str, value: &[u8], ttl: Option<Duration>) -> Result<()> {
        let expires = ttl.map(|ttl| Instant::now() + ttl);
        self.state().keys.insert(key.to_owned(), Key { value: value.to_owned(), expires });
        Ok(())
    }

    async fn list_keys(&self, prefix: &str) -> Result<BTreeMap<String, Vec<u8>>> {
        let mut state = self.state();
        let now = Instant::now();
        state.keys.retain(|_, k| k.expires.is_none_or(|t| now < t));
        let matching = state.keys.range(prefix.to_owned()..).take_while(|(name, _)| name.starts_with(prefix));
        Ok(matching.map(|(name, k)| (name.clone(), k.value.clone())).collect())
    }

    async fn delete_key(&self, key: &str) -> Result<()> {
        self.state().keys.remove(key);
        Ok(())
    }

    async fn acquire_lease(&self, name: &str, holder: &str, ttl: Duration) -> Result<String> {
        let mut state = self.state();
        let now = Instant::now();
        if let Some(lease) = state.leases.get(name)
            && lease.holder != holder
            && now < lease.expires
        {
            return Ok(lease.holder.clone());
        }
        state.leases.insert(name.to_owned(), Lease { holder: holder.to_owned(), expires: now + ttl });
        Ok(holder.to_owned())
    }

    async fn append_audit(&self, entry: v1::AuditEntry) -> Result<()> {
        let mut state = self.state();
        if state.audit.len() == AUDIT_MAX {
            state.audit.pop_front();
        }
        state.audit.push_back(entry);
        Ok(())
    }

    async fn list_audit(&self, subject: &str, limit: usize) -> Result<Vec<v1::AuditEntry>> {
        let limit = if limit == 0 { DEFAULT_LIMIT } else { limit };
        let state = self.state();
        let matching = state.audit.iter().rev().filter(|e| subject.is_empty() || e.subject.name == subject);
        Ok(matching.take(limit).cloned().collect())
    }

    async fn append_flows(&self, flows: Vec<v1::Flow>) -> Result<()> {
        let mut state = self.state();
        let cutoff = SystemTime::now() - FLOW_RETENTION;
        while state.flows.front().is_some_and(|f| system_time(&f.end_time) < cutoff) {
            state.flows.pop_front();
        }
        state.flows.extend(flows);
        Ok(())
    }

    async fn list_flows(&self, req: &v1::FlowsRequest) -> Result<Vec<v1::Flow>> {
        let limit = if req.limit > 0 { req.limit as usize } else { DEFAULT_LIMIT };
        let state = self.state();
        Ok(state.flows.iter().rev().filter(|f| flow_matches(f, req)).take(limit).cloned().collect())
    }

    fn close(&self) {
        self.broker.close_all();
    }
}
