use std::panic::resume_unwind;
use std::sync::Arc;
use std::time::Duration;

use atellar_api::v1::{self, EventType};
use atellar_api::{Enumeration, enum_name};
use atellar_store::{AnyObject, Event, Kind, ListOptions, Postgres, Store, new_id};
use sqlx::{AssertSqlSafe, Connection, PgConnection, raw_sql};
use tokio::time::timeout;

use crate::conformance::{next_event, object};

/// A fresh schema in the database of ATELLAR_TEST_DATABASE_URL.
pub struct Database {
    url: String,
    /// A connection to the schema.
    admin: PgConnection,
}

impl Database {
    pub async fn open(&self) -> Postgres {
        Postgres::open(&self.url).await.unwrap()
    }
}

/// Runs a test on its own schema, dropped afterwards. Skips it without a test
/// database.
pub async fn with_database<F>(test: impl FnOnce(Database) -> F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let Ok(base) = std::env::var("ATELLAR_TEST_DATABASE_URL") else {
        eprintln!("skipped: ATELLAR_TEST_DATABASE_URL not set");
        return;
    };
    let schema = new_id("storetest");
    let mut admin = PgConnection::connect(&base).await.unwrap();
    raw_sql(AssertSqlSafe(format!("CREATE SCHEMA {schema}; SET search_path TO {schema}")))
        .execute(&mut admin)
        .await
        .unwrap();
    let url = format!("{base}{}search_path={schema}", if base.contains('?') { '&' } else { '?' });
    let result = tokio::spawn(test(Database { url, admin })).await;
    let mut admin = PgConnection::connect(&base).await.unwrap();
    raw_sql(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE"))).execute(&mut admin).await.unwrap();
    if let Err(e) = result {
        resume_unwind(e.into_panic());
    }
}

fn config(name: &str, annotation: &str) -> AnyObject {
    let mut obj = object(Kind::Configs, "n", name);
    obj.meta_mut().annotations.insert("note".into(), annotation.into());
    obj
}

#[tokio::test]
async fn events_reach_every_store() {
    with_database(|db| async move {
        let (a, b) = (db.open().await, db.open().await);
        let (mut sub_a, mut sub_b) = (a.subscribe(), b.subscribe());
        let big = "x".repeat(10_000); // over the NOTIFY limit

        let mut want = Vec::new();
        want.push((EventType::Added, a.create(config("c", ""), "").await.unwrap()));
        want.push((EventType::Added, a.create(config("big", &big), "").await.unwrap()));
        want.push((EventType::Modified, b.update(config("big", &big)).await.unwrap()));
        want.push((EventType::Deleted, a.delete(Kind::Configs, "n", "big").await.unwrap()));
        for (ty, object) in want {
            let want = Event { kind: Kind::Configs, ty, object: Some(object) };
            assert_eq!(next_event(&mut sub_a).await, want);
            assert_eq!(next_event(&mut sub_b).await, want);
        }
        // Each write arrived exactly once.
        let extra = async {
            tokio::select! { e = sub_a.recv() => e, e = sub_b.recv() => e }
        };
        assert!(timeout(Duration::from_millis(200), extra).await.is_err());
    })
    .await;
}

/// The payloads other versions send and expect.
#[tokio::test]
async fn notification_format() {
    with_database(|mut db| async move {
        let store = db.open().await;
        let mut sub = store.subscribe();
        raw_sql(
            r#"SELECT pg_notify(current_schema(), '{"t":"unknown_kind","e":1,"o":{}}');
            SELECT pg_notify(current_schema(), '{"t":"configs","e":99,"o":{}}');
            SELECT pg_notify(current_schema(), '{"t":"configs","e":1,"o":{"meta":{"name":"a","resourceVersion":"7"}}}');
            INSERT INTO notifications (id, payload) VALUES (5, '{"t":"nodes","e":3,"o":{"meta":{"name":"b"}}}');
            SELECT pg_notify(current_schema(), '{"x":5}')"#,
        )
        .execute(&mut db.admin)
        .await
        .unwrap();
        let e = next_event(&mut sub).await;
        assert_eq!((e.kind, e.ty), (Kind::Configs, EventType::Added));
        let meta = e.object.as_ref().unwrap().meta();
        assert_eq!((meta.name.as_str(), meta.resource_version), ("a", 7));
        let e = next_event(&mut sub).await;
        assert_eq!((e.kind, e.ty), (Kind::Nodes, EventType::Deleted));

        let mut listener =
            sqlx::postgres::PgListener::connect(&std::env::var("ATELLAR_TEST_DATABASE_URL").unwrap()).await.unwrap();
        let schema: String = sqlx::query_scalar("SELECT current_schema()").fetch_one(&mut db.admin).await.unwrap();
        listener.listen(&schema).await.unwrap();
        let mut receive = async || {
            let n = timeout(Duration::from_secs(5), listener.recv()).await.unwrap().unwrap();
            serde_json::from_str::<serde_json::Value>(n.payload()).unwrap()
        };
        let created = store.create(config("c", ""), "").await.unwrap();
        assert_eq!(receive().await, serde_json::json!({"t": "configs", "e": 1, "o": created}));
        let created = store.create(config("big", &"x".repeat(10_000)), "").await.unwrap();
        let overflow = receive().await;
        assert_eq!(overflow, serde_json::json!({"x": overflow["x"].as_i64().unwrap()}));
        let stored: String = sqlx::query_scalar("SELECT payload::text FROM notifications WHERE id = $1")
            .bind(overflow["x"].as_i64())
            .fetch_one(&mut db.admin)
            .await
            .unwrap();
        let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
        assert_eq!(stored, serde_json::json!({"t": "configs", "e": 1, "o": created}));
    })
    .await;
}

#[tokio::test]
async fn listener_reconnects() {
    with_database(|mut db| async move {
        let store = db.open().await;
        let mut sub = store.subscribe();
        raw_sql(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
            WHERE query LIKE 'LISTEN %' AND query LIKE '%' || current_schema() || '%'",
        )
        .execute(&mut db.admin)
        .await
        .unwrap();
        // Events may have been missed, so the old subscription ends.
        assert_eq!(timeout(Duration::from_secs(5), sub.recv()).await, Ok(None));
        let mut sub = store.subscribe();
        store.create(config("c", ""), "").await.unwrap();
        assert_eq!(next_event(&mut sub).await.object.unwrap().meta().name, "c");
    })
    .await;
}

#[tokio::test]
async fn concurrent_open() {
    with_database(|db| async move {
        let db = Arc::new(db);
        let opens: Vec<_> = (0..4)
            .map(|_| {
                let db = db.clone();
                tokio::spawn(async move { drop(db.open().await) })
            })
            .collect();
        for open in opens {
            open.await.unwrap();
        }
        db.open().await; // nothing left to apply
    })
    .await;
}

#[tokio::test]
async fn open_reports_why_it_failed() {
    let start = std::time::Instant::now();
    let err = Postgres::open("postgres://u@127.0.0.1:1/x").await.err().unwrap();
    assert!(format!("{err:#}").contains("refused"), "{err:#}");
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn closed_store_fails_calls() {
    with_database(|db| async move {
        let store = db.open().await;
        store.close();
        assert!(store.list(Kind::Configs, &ListOptions::default()).await.is_err());
    })
    .await;
}

fn enum_names<E: Enumeration + 'static>() -> Vec<String> {
    let mut names: Vec<_> = E::values().iter().map(|&v| enum_name::<E>(v.into())).collect();
    names.sort();
    names
}

/// Catches a kind, typed column or enum value added without a migration.
#[tokio::test]
async fn schema_matches_kinds() {
    with_database(|mut db| async move {
        db.open().await;
        for kind in Kind::ALL {
            let mut want = kind.columns().to_vec();
            want.extend(["id", "namespace", "name", "labels", "annotations", "resource_version"]);
            want.extend(["create_time", "update_time", "data"]);
            want.sort();
            let got: Vec<String> = sqlx::query_scalar(
                r#"SELECT column_name::text FROM information_schema.columns
                WHERE table_schema = current_schema() AND table_name = $1 ORDER BY column_name COLLATE "C""#,
            )
            .bind(kind.table())
            .fetch_all(&mut db.admin)
            .await
            .unwrap();
            assert_eq!(got, want, "{}", kind.table());
        }

        let mut want = vec![
            ("network_type".to_owned(), enum_names::<v1::NetworkType>()),
            ("node_state".to_owned(), enum_names::<v1::NodeState>()),
            ("container_phase".to_owned(), enum_names::<v1::ContainerPhase>()),
            ("job_phase".to_owned(), enum_names::<v1::JobPhase>()),
            ("service_mode".to_owned(), enum_names::<v1::ServiceMode>()),
            ("ingress_protocol".to_owned(), enum_names::<v1::IngressProtocol>()),
            ("subject_type".to_owned(), enum_names::<v1::SubjectType>()),
            ("join_token_kind".to_owned(), enum_names::<v1::JoinTokenKind>()),
        ];
        want.sort();
        let got: Vec<(String, Vec<String>)> = sqlx::query_as(
            r#"SELECT t.typname::text, array_agg(e.enumlabel::text ORDER BY e.enumlabel COLLATE "C")
            FROM pg_enum e JOIN pg_type t ON t.oid = e.enumtypid
            WHERE t.typnamespace = current_schema()::regnamespace GROUP BY t.typname ORDER BY t.typname COLLATE "C""#,
        )
        .fetch_all(&mut db.admin)
        .await
        .unwrap();
        assert_eq!(got, want);
    })
    .await;
}
