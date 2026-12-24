//! What every store must do.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use atellar_api::v1::{self, ContainerPhase, EventType};
use atellar_api::{Timestamp, system_time, timestamp};
use atellar_events::Subscription;
use atellar_store::{AnyObject, Error, Event, Kind, ListOptions, Memory, Result, Store, Table, watch};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::postgres::with_database;

/// Bounds the wait for an event; PostgreSQL delivers asynchronously.
const EVENT_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs every case on an empty store of each implementation.
macro_rules! conformance {
    ($($case:ident)*) => {
        mod memory {
            $(#[tokio::test]
            async fn $case() {
                super::$case(super::Arc::new(super::Memory::default())).await;
            })*
        }
        mod postgres {
            $(#[tokio::test]
            async fn $case() {
                super::with_database(|db| async move { super::$case(super::Arc::new(db.open().await)).await }).await;
            })*
        }
    };
}

conformance! {
    every_kind create request_id get list update delete mutate subscribe watches next keys lease audit flows
}

fn meta(namespace: &str, name: &str, labels: &[(&str, &str)]) -> v1::Meta {
    v1::Meta {
        namespace: namespace.into(),
        name: name.into(),
        labels: labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        ..Default::default()
    }
}

fn container(namespace: &str, name: &str, node: &str, phase: ContainerPhase, labels: &[(&str, &str)]) -> v1::Container {
    v1::Container {
        meta: meta(namespace, name, labels).into(),
        spec: v1::ContainerSpec { image: "nginx".into(), ..Default::default() }.into(),
        status: v1::ContainerStatus { node: node.into(), phase: phase.into(), ..Default::default() }.into(),
        ..Default::default()
    }
}

/// An object of any kind with only its namespace and name set.
pub fn object(kind: Kind, namespace: &str, name: &str) -> AnyObject {
    let mut obj = kind.from_json("{}").unwrap();
    *obj.meta_mut() = meta(namespace, name, &[]);
    obj
}

fn names(objects: &[AnyObject]) -> Vec<String> {
    objects.iter().map(|o| format!("{}/{}", o.meta().namespace, o.meta().name)).collect()
}

/// The error a call is expected to return, if any.
#[derive(Debug, PartialEq)]
enum Want {
    Ok,
    NotFound,
    Exists,
    Conflict,
}

fn outcome<T>(r: &Result<T>) -> Want {
    match r {
        Ok(_) => Want::Ok,
        Err(Error::NotFound) => Want::NotFound,
        Err(Error::Exists) => Want::Exists,
        Err(Error::Conflict) => Want::Conflict,
        Err(Error::Backend(e)) => panic!("{e:#}"),
    }
}

pub async fn next_event(sub: &mut Subscription<Event>) -> Event {
    timeout(EVENT_TIMEOUT, sub.recv()).await.expect("no event").expect("event channel closed")
}

/// Runs every kind through its whole life, so a store cannot miss a table or a
/// typed column.
async fn every_kind(s: Arc<dyn Store>) {
    for &kind in Kind::ALL {
        let created = s.create(object(kind, "ns", "x"), "").await.unwrap();
        let m = created.meta();
        assert!(m.id.starts_with(&format!("{}_", kind.prefix())), "{}", m.id);
        let namespace = if kind.namespaced() { "ns" } else { "" };
        assert_eq!(m.namespace, namespace);
        assert_eq!(s.get(kind, namespace, "x").await.unwrap(), created);
        assert_eq!(s.list(kind, &ListOptions::default()).await.unwrap(), std::slice::from_ref(&created));
        let updated = s.update(created).await.unwrap();
        let deleted = s.delete(kind, namespace, "x").await.unwrap();
        assert!(deleted.meta().resource_version > updated.meta().resource_version);
        assert_eq!(outcome(&s.get(kind, namespace, "x").await), Want::NotFound);
    }
}

async fn create(s: Arc<dyn Store>) {
    let mut want = container("a", "c1", "", ContainerPhase::Unspecified, &[("app", "web")]);
    want.meta.get_or_insert_default().annotations.insert("note".into(), "x".into());
    let got = s.create(want.clone().into(), "").await.unwrap();
    let m = got.meta();
    assert!(m.resource_version > 0 && m.create_time.is_set());
    assert_eq!(m.create_time, m.update_time);
    let w = want.meta.get_or_insert_default();
    w.id = m.id.clone();
    w.resource_version = m.resource_version;
    w.create_time = m.create_time.clone();
    w.update_time = m.update_time.clone();
    assert_eq!(got, want.into());
    assert_eq!(s.get(Kind::Containers, "a", "c1").await.unwrap(), got);

    let mut version = m.resource_version;
    for (name, obj, want) in [
        ("same name same namespace", object(Kind::Containers, "a", "c1"), Want::Exists),
        ("same name other namespace", object(Kind::Containers, "b", "c1"), Want::Ok),
        ("same name other kind", object(Kind::Jobs, "a", "c1"), Want::Ok),
        ("cluster-wide", object(Kind::Nodes, "ignored", "n1"), Want::Ok),
        ("cluster-wide clears namespace before the name check", object(Kind::Nodes, "other", "n1"), Want::Exists),
    ] {
        let got = s.create(obj, "").await;
        assert_eq!(outcome(&got), want, "{name}");
        if let Ok(got) = got {
            assert!(got.meta().resource_version > version, "{name}");
            version = got.meta().resource_version;
        }
    }
    assert_eq!(s.get(Kind::Nodes, "", "n1").await.unwrap().meta().namespace, "");
}

async fn request_id(s: Arc<dyn Store>) {
    let first = s.create(object(Kind::Configs, "a", "x"), "req1").await.unwrap();
    for (name, obj, request_id, replay, want) in [
        ("retry returns the original", object(Kind::Configs, "a", "x"), "req1", true, Want::Ok),
        ("retry with other content returns the original", object(Kind::Configs, "a", "y"), "req1", true, Want::Ok),
        ("same request ID in another table", object(Kind::Secrets, "a", "x"), "req1", false, Want::Ok),
        ("new request ID, taken name", object(Kind::Configs, "a", "x"), "req2", false, Want::Exists),
        ("failed request ID is not remembered", object(Kind::Configs, "a", "z"), "req2", false, Want::Ok),
    ] {
        let got = s.create(obj, request_id).await;
        assert_eq!(outcome(&got), want, "{name}");
        if let Ok(got) = got {
            assert_eq!(got == first, replay, "{name}");
        }
    }
    assert_eq!(names(&s.list(Kind::Configs, &ListOptions::default()).await.unwrap()), ["a/x", "a/z"]);

    // Concurrent retries create one object.
    let mut retries = JoinSet::new();
    for _ in 0..8 {
        let s = s.clone();
        retries.spawn(async move { s.create(object(Kind::Configs, "b", "c"), "req3").await.unwrap() });
    }
    let created = retries.join_all().await;
    assert!(created.iter().all(|o| *o == created[0]), "{created:?}");
}

async fn get(s: Arc<dyn Store>) {
    s.create(object(Kind::Containers, "a", "c1"), "").await.unwrap();
    for (name, namespace, item, want) in [
        ("found", "a", "c1", Want::Ok),
        ("other namespace", "b", "c1", Want::NotFound),
        ("missing", "a", "c2", Want::NotFound),
    ] {
        let got = s.get(Kind::Containers, namespace, item).await;
        assert_eq!(outcome(&got), want, "{name}");
        if let Ok(got) = got {
            assert_eq!(got.meta().name, item, "{name}");
        }
    }
}

async fn list(s: Arc<dyn Store>) {
    let web = &[("app", "web"), ("tier", "front")];
    let api = &[("app", "api"), ("tier", "back")];
    for c in [
        container("a-b", "c1", "n1", ContainerPhase::Running, web),
        container("a", "c2", "n2", ContainerPhase::Pending, api),
        container("a", "c1", "n1", ContainerPhase::Running, web),
        container("b", "c3", "n2", ContainerPhase::Running, api),
    ] {
        s.create(c.into(), "").await.unwrap();
    }
    for (i, network_type) in
        [v1::NetworkType::Default, v1::NetworkType::Private, v1::NetworkType::Private].into_iter().enumerate()
    {
        let ns = v1::Namespace {
            meta: meta("", &format!("ns{i}"), &[]).into(),
            network_type: network_type.into(),
            namespace_id: 7 + i as u32,
            ..Default::default()
        };
        s.create(ns.into(), "").await.unwrap();
    }
    for (i, state) in [v1::NodeState::Ready, v1::NodeState::NotReady].into_iter().enumerate() {
        let n = v1::Node {
            meta: meta("", &format!("n{i}"), &[]).into(),
            cluster: "eu".into(),
            status: v1::NodeStatus { state: state.into(), ..Default::default() }.into(),
            ..Default::default()
        };
        s.create(n.into(), "").await.unwrap();
    }
    let job = v1::Job {
        meta: meta("a", "j1", &[]).into(),
        owner: "cj1".into(),
        status: v1::JobStatus { phase: v1::JobPhase::Succeeded.into(), ..Default::default() }.into(),
        ..Default::default()
    };
    s.create(job.into(), "").await.unwrap();

    let opts = |namespace: &str, selector: &[(&str, &str)], fields: &[(&'static str, &str)]| ListOptions {
        namespace: namespace.into(),
        selector: selector.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        fields: fields.iter().map(|(k, v)| (*k, v.to_string())).collect(),
    };
    let field = |column, value: &str| ListOptions::field(column, value);
    let cases: &[(&str, Kind, ListOptions, &[&str])] = &[
        ("ordered", Kind::Containers, opts("", &[], &[]), &["a/c1", "a/c2", "a-b/c1", "b/c3"]),
        ("namespace", Kind::Containers, opts("a", &[], &[]), &["a/c1", "a/c2"]),
        ("missing namespace", Kind::Containers, opts("z", &[], &[]), &[]),
        ("selector", Kind::Containers, opts("", &[("app", "web")], &[]), &["a/c1", "a-b/c1"]),
        ("all pairs must match", Kind::Containers, opts("", &[("app", "web"), ("tier", "back")], &[]), &[]),
        ("selector and namespace", Kind::Containers, opts("b", &[("tier", "back")], &[]), &["b/c3"]),
        ("enum field", Kind::Containers, field("phase", "running"), &["a/c1", "a-b/c1", "b/c3"]),
        ("two fields", Kind::Containers, field("phase", "running").and_field("node", "n2"), &["b/c3"]),
        ("one field twice", Kind::Containers, field("node", "n1").and_field("node", "n2"), &[]),
        ("everything", Kind::Containers, opts("a", &[("app", "api")], &[("node", "n2")]), &["a/c2"]),
        ("empty text field", Kind::Containers, field("owner", ""), &["a/c1", "a/c2", "a-b/c1", "b/c3"]),
        ("invalid enum value", Kind::Containers, field("phase", "bogus"), &[]),
        ("unknown field", Kind::Containers, field("bogus", "x"), &[]),
        ("namespace id", Kind::Namespaces, field("namespace_id", "8"), &["/ns1"]),
        ("invalid namespace id", Kind::Namespaces, field("namespace_id", "x"), &[]),
        ("namespace id out of range", Kind::Namespaces, field("namespace_id", "99999999999999999999"), &[]),
        ("network type", Kind::Namespaces, field("network_type", "private"), &["/ns1", "/ns2"]),
        ("node state with underscore", Kind::Nodes, field("state", "not_ready"), &["/n1"]),
        ("node cluster", Kind::Nodes, field("cluster", "eu"), &["/n0", "/n1"]),
        ("job phase and owner", Kind::Jobs, field("phase", "succeeded").and_field("owner", "cj1"), &["a/j1"]),
        ("unset enum", Kind::Jobs, field("phase", "unspecified"), &[]),
    ];
    for (name, kind, opts, want) in cases {
        assert_eq!(names(&s.list(*kind, opts).await.unwrap()), *want, "{name}");
    }
}

async fn update(s: Arc<dyn Store>) {
    let created = s.create(container("a", "c1", "n1", ContainerPhase::Pending, &[]).into(), "").await.unwrap();
    let orig = created.meta();
    let stale = orig.resource_version;
    type Change = Box<dyn Fn(&mut v1::Meta) + Send + Sync>;
    let cases: Vec<(&str, Change, Want)> = vec![
        ("current version", Box::new(|_| {}), Want::Ok),
        ("stale version", Box::new(move |m| m.resource_version = stale), Want::Conflict),
        ("zero version skips the check", Box::new(|m| m.resource_version = 0), Want::Ok),
        ("missing", Box::new(|m| m.name = "c2".into()), Want::NotFound),
        (
            "id and create time are kept",
            Box::new(|m| {
                m.id = "ctr_other".into();
                m.create_time = Timestamp { seconds: 1, ..Default::default() }.into();
            }),
            Want::Ok,
        ),
    ];
    for (i, (name, change, want)) in cases.into_iter().enumerate() {
        let current = s.get(Kind::Containers, "a", "c1").await.unwrap();
        let step = i.to_string();
        let mut new = container("a", "c1", "n1", ContainerPhase::Running, &[]);
        let m = new.meta.get_or_insert_default();
        *m = current.meta().clone();
        m.labels = [("step".to_owned(), step.clone())].into_iter().collect();
        change(m);
        let got = s.update(new.into()).await;
        assert_eq!(outcome(&got), want, "{name}");
        let Ok(got) = got else { continue };
        let m = got.meta();
        assert!(m.resource_version > current.meta().resource_version, "{name}");
        assert_eq!((&m.id, &m.create_time), (&orig.id, &orig.create_time), "{name}");
        assert!(system_time(&m.update_time) >= system_time(&m.create_time), "{name}");
        assert_eq!(s.get(Kind::Containers, "a", "c1").await.unwrap(), got, "{name}");
        // Typed columns and labels follow the update.
        let opts = ListOptions {
            selector: BTreeMap::from([("step".to_owned(), step)]),
            ..ListOptions::field("phase", "running")
        };
        assert_eq!(s.list(Kind::Containers, &opts).await.unwrap(), [got], "{name}");
    }
}

async fn delete(s: Arc<dyn Store>) {
    let mut want = s.create(container("a", "c1", "n1", ContainerPhase::Running, &[]).into(), "").await.unwrap();
    s.create(object(Kind::Nodes, "", "n1"), "").await.unwrap();
    let got = s.delete(Kind::Containers, "a", "c1").await.unwrap();
    assert!(got.meta().resource_version > want.meta().resource_version);
    want.meta_mut().resource_version = got.meta().resource_version;
    assert_eq!(got, want);
    for (name, kind, namespace, item, want) in [
        ("deleted", Kind::Containers, "a", "c1", Want::NotFound),
        ("missing", Kind::Containers, "a", "c9", Want::NotFound),
        ("cluster-wide ignores namespace", Kind::Nodes, "x", "n1", Want::Ok),
    ] {
        assert_eq!(outcome(&s.delete(kind, namespace, item).await), want, "{name}");
    }
}

/// Concurrent read-modify-writes through the typed view lose no update.
async fn mutate(s: Arc<dyn Store>) {
    s.create(object(Kind::Configs, "a", "x"), "").await.unwrap();
    let mut writers = JoinSet::new();
    for i in 0..8 {
        let table = Table::<v1::Config>::new(s.clone());
        writers.spawn(async move {
            let set = |c: &mut v1::Config| {
                c.meta.get_or_insert_default().labels.insert(i.to_string(), String::new());
                true
            };
            table.mutate("a", "x", set).await.unwrap();
        });
    }
    writers.join_all().await;
    let table = Table::<v1::Config>::new(s);
    let config = table.get("a", "x").await.unwrap();
    assert_eq!(config.meta.labels.len(), 8);
    // Returning false skips the write.
    assert_eq!(table.mutate("a", "x", |_| false).await.unwrap(), config);
    assert_eq!(table.get("a", "x").await.unwrap(), config);
    assert!(table.find("a", "y").await.unwrap().is_none());
}

async fn subscribe(s: Arc<dyn Store>) {
    let mut sub = s.subscribe();
    let c = s.create(object(Kind::Containers, "a", "c1"), "").await.unwrap();
    let n = s.create(object(Kind::Nodes, "", "n1"), "").await.unwrap();
    let mut new = container("a", "c1", "n1", ContainerPhase::Running, &[]);
    new.meta = c.meta().clone().into();
    let u = s.update(new.into()).await.unwrap();
    let d = s.delete(Kind::Containers, "a", "c1").await.unwrap();
    let mut version = 0;
    for (ty, object) in
        [(EventType::Added, c), (EventType::Added, n), (EventType::Modified, u), (EventType::Deleted, d)]
    {
        assert!(object.meta().resource_version > version);
        version = object.meta().resource_version;
        assert_eq!(next_event(&mut sub).await, Event { kind: object.kind(), ty, object: Some(object) });
    }
    s.close();
    assert_eq!(timeout(EVENT_TIMEOUT, sub.recv()).await, Ok(None));
}

async fn watches(s: Arc<dyn Store>) {
    let kind = Kind::Containers;
    let c1 = s.create(object(kind, "a", "c1"), "").await.unwrap();
    s.create(object(kind, "b", "c2"), "").await.unwrap();
    let mut events = watch(&s, kind, ListOptions::namespace("a")).await.unwrap();

    assert_eq!(next_event(&mut events).await, Event { kind, ty: EventType::Added, object: Some(c1.clone()) });
    assert_eq!(next_event(&mut events).await, Event { kind, ty: EventType::Synced, object: None });
    s.create(object(kind, "b", "c4"), "").await.unwrap();
    s.create(object(Kind::Jobs, "a", "j1"), "").await.unwrap();
    let c3 = s.create(object(kind, "a", "c3"), "").await.unwrap();
    let u1 = s.update(c1).await.unwrap();
    let d3 = s.delete(kind, "a", "c3").await.unwrap();
    // Writes outside the filter would arrive before these.
    for (ty, object) in [(EventType::Added, c3), (EventType::Modified, u1), (EventType::Deleted, d3)] {
        assert_eq!(next_event(&mut events).await, Event { kind, ty, object: Some(object) });
    }

    s.close();
    assert_eq!(timeout(EVENT_TIMEOUT, events.recv()).await, Ok(None));
}

async fn next(s: Arc<dyn Store>) {
    for (counter, want) in [("a", 1), ("a", 2), ("b", 1), ("a", 3), ("b", 2)] {
        assert_eq!(s.next(counter).await.unwrap(), want, "{counter}");
    }
    let mut workers = JoinSet::new();
    for _ in 0..8 {
        let s = s.clone();
        workers.spawn(async move {
            let mut values = Vec::new();
            for _ in 0..25 {
                values.push(s.next("c").await.unwrap());
            }
            values
        });
    }
    let mut values = workers.join_all().await.concat();
    values.sort();
    assert_eq!(values, (1..=200).collect::<Vec<_>>());
}

async fn keys(s: Arc<dyn Store>) {
    const TTL: Duration = Duration::from_millis(500);
    for (key, value, ttl) in [
        ("a/1", "old", None),
        ("a/1", "one", None),
        ("a_3", "three", None),
        ("b/1", "b", Some(TTL)),
        ("b/1", "b", None), // overwriting drops the expiry
        ("a/2", "two", Some(TTL)),
    ] {
        s.set_key(key, value.as_bytes(), ttl).await.unwrap();
    }
    let check = async |prefix: &str, want: &[(&str, &str)]| {
        let want: BTreeMap<_, _> = want.iter().map(|(k, v)| (k.to_string(), v.as_bytes().to_vec())).collect();
        assert_eq!(s.list_keys(prefix).await.unwrap(), want, "{prefix:?}");
    };
    check("a/", &[("a/1", "one"), ("a/2", "two")]).await;
    check("a_", &[("a_3", "three")]).await;
    check("", &[("a/1", "one"), ("a/2", "two"), ("a_3", "three"), ("b/1", "b")]).await;
    s.delete_key("a/1").await.unwrap();
    s.delete_key("missing").await.unwrap();
    sleep(TTL + Duration::from_millis(50)).await;
    check("a/", &[]).await;
    check("", &[("a_3", "three"), ("b/1", "b")]).await;
}

async fn lease(s: Arc<dyn Store>) {
    const TTL: Duration = Duration::from_millis(900);
    for (i, (after, lease, holder, want)) in [
        (0, "l", "a", "a"),
        (0, "l", "b", "a"),
        (0, "other", "b", "b"),
        (600, "l", "a", "a"), // renewal
        (600, "l", "b", "a"), // past the first expiry, before the renewed one
        (950, "l", "b", "b"),
        (0, "l", "a", "b"),
    ]
    .into_iter()
    .enumerate()
    {
        sleep(Duration::from_millis(after)).await;
        assert_eq!(s.acquire_lease(lease, holder, TTL).await.unwrap(), want, "step {i}");
    }
}

async fn audit(s: Arc<dyn Store>) {
    let now = timestamp(SystemTime::now());
    let mut entries = Vec::new();
    for i in 0..5 {
        let entry = v1::AuditEntry {
            id: i.to_string(),
            time: Timestamp { seconds: now.seconds + i, ..Default::default() }.into(),
            subject: v1::SubjectRef {
                r#type: "user".into(),
                name: ["alice", "bob"][i as usize % 2].into(),
                ..Default::default()
            }
            .into(),
            action: "/x".into(),
            result: "OK".into(),
            ..Default::default()
        };
        s.append_audit(entry.clone()).await.unwrap();
        entries.push(entry);
    }
    let cases: &[(&str, &str, usize, &[usize])] = &[
        ("all, newest first", "", 10, &[4, 3, 2, 1, 0]),
        ("default limit", "", 0, &[4, 3, 2, 1, 0]),
        ("limit", "", 2, &[4, 3]),
        ("huge limit", "", usize::MAX, &[4, 3, 2, 1, 0]),
        ("subject", "alice", 10, &[4, 2, 0]),
        ("subject and limit", "bob", 1, &[3]),
        ("unknown subject", "carol", 10, &[]),
    ];
    for (name, subject, limit, want) in cases {
        let want: Vec<_> = want.iter().map(|&i| entries[i].clone()).collect();
        assert_eq!(s.list_audit(subject, *limit).await.unwrap(), want, "{name}");
    }
    // An entry without time and subject is kept as it is.
    s.append_audit(v1::AuditEntry::default()).await.unwrap();
    assert_eq!(s.list_audit("", 1).await.unwrap(), [v1::AuditEntry::default()]);
}

async fn flows(s: Arc<dyn Store>) {
    let now = SystemTime::now();
    let flow = |i: u32, namespace: &str, container: &str, node: &str, end: SystemTime| v1::Flow {
        start_time: timestamp(end - Duration::from_secs(1)).into(),
        end_time: timestamp(end).into(),
        namespace: namespace.into(),
        container: container.into(),
        node: node.into(),
        src: "10.0.0.1".into(),
        dst: "10.0.0.2".into(),
        dst_port: i,
        protocol: v1::Protocol::Tcp.into(),
        packets: 1,
        bytes: 100,
        ..Default::default()
    };
    s.append_flows(vec![flow(99, "a", "c1", "n1", now - Duration::from_secs(7200))]).await.unwrap();
    let flows = [flow(0, "a", "c1", "n1", now), flow(1, "a", "c2", "n1", now), flow(2, "b", "c3", "n2", now)];
    s.append_flows(flows[..2].to_vec()).await.unwrap();
    s.append_flows(flows[2..].to_vec()).await.unwrap();
    s.append_flows(Vec::new()).await.unwrap();

    let req = |namespace: &str, container: &str, node: &str, limit| v1::FlowsRequest {
        namespace: namespace.into(),
        container: container.into(),
        node: node.into(),
        limit,
        ..Default::default()
    };
    let cases: &[(&str, v1::FlowsRequest, &[usize])] = &[
        ("all, newest first, old pruned", req("", "", "", 0), &[2, 1, 0]),
        ("namespace", req("a", "", "", 0), &[1, 0]),
        ("container", req("", "c1", "", 0), &[0]),
        ("node", req("", "", "n2", 0), &[2]),
        ("namespace and node", req("b", "", "n1", 0), &[]),
        ("limit", req("", "", "", 2), &[2, 1]),
        ("negative limit", req("", "", "", -1), &[2, 1, 0]),
    ];
    for (name, req, want) in cases {
        let want: Vec<_> = want.iter().map(|&i| flows[i].clone()).collect();
        assert_eq!(s.list_flows(req).await.unwrap(), want, "{name}");
    }
}
