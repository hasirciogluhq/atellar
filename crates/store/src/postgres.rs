//! Kind tables share one generic implementation driven by [`Kind`] (table name
//! and typed columns), so a new kind needs only a migration. Statements get an
//! object as one JSON row and let `jsonb_populate_record` convert each value to
//! its column's type (enums, bigint, timestamps).

mod migrate;
mod notify;
mod options;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Context;
use async_trait::async_trait;
use atellar_api::v1::{self, EventType};
use atellar_api::{Timestamp, timestamp};
use atellar_events::{Broker, Subscription};
use serde::Serialize;
use sqlx::postgres::PgPoolOptions;
use sqlx::types::Json;
use sqlx::types::time::OffsetDateTime;
use sqlx::{AssertSqlSafe, Connection, PgConnection, PgPool, QueryBuilder};
use tokio_util::task::AbortOnDropHandle;

use crate::kind::from_json;
use crate::{AnyObject, DEFAULT_LIMIT, Error, Event, Kind, ListOptions, Result, Store, new_id};

/// How long a call waits for a connection before it fails.
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);

/// The columns of every kind table, followed by its typed ones.
const COMMON_COLUMNS: &str =
    "id, namespace, name, labels, annotations, resource_version, create_time, update_time, data";

/// The PostgreSQL store: a connection pool plus one listening connection.
///
/// Every write runs `pg_notify` in its transaction, and each store listens and
/// publishes what arrives to its broker, so subscribers see the writes of every
/// process, their own included, exactly once and in commit order.
pub struct Postgres {
    pool: PgPool,
    broker: Arc<Broker<Event>>,
    listener: AbortOnDropHandle<()>,
}

impl Postgres {
    /// Connects, applies migrations and starts listening for events. `url` is a
    /// URL or a `key=value` connection string; it may set `search_path` to keep
    /// several stores in one database.
    pub async fn open(url: &str) -> anyhow::Result<Self> {
        let options = options::parse(url).context("database URL")?;
        // Not from the pool, which retries a refused connection until its
        // timeout and then hides the reason.
        let mut conn = PgConnection::connect_with(&options.connect).await.context("connect to the database")?;
        migrate::run(&mut conn).await.context("migrate")?;
        conn.close().await?;

        let mut pool = PgPoolOptions::new().acquire_timeout(ACQUIRE_TIMEOUT);
        if let Some(max) = options.max_connections {
            pool = pool.max_connections(max);
        }
        let pool = pool.connect_lazy_with(options.connect.clone());
        let broker = Arc::new(Broker::default());
        let listener = notify::Listener::connect(&options.connect, pool.clone(), broker.clone()).await?;
        Ok(Self { pool, broker, listener: AbortOnDropHandle::new(tokio::spawn(listener.run())) })
    }
}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        Error::Backend(e.into())
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Backend(e.into())
    }
}

/// The JSON of one row of a kind table.
#[derive(Serialize)]
struct Row<'a> {
    #[serde(flatten)]
    typed: BTreeMap<&'static str, String>,
    id: &'a str,
    namespace: &'a str,
    name: &'a str,
    labels: &'a buffa::Map<String, String>,
    annotations: &'a buffa::Map<String, String>,
    resource_version: i64,
    create_time: &'a Timestamp,
    update_time: &'a Timestamp,
    data: &'a AnyObject,
}

impl<'a> Row<'a> {
    fn new(data: &'a AnyObject) -> Self {
        let m = data.meta();
        Row {
            typed: data.kind().columns().iter().copied().zip(data.columns()).collect(),
            id: &m.id,
            namespace: &m.namespace,
            name: &m.name,
            labels: &m.labels,
            annotations: &m.annotations,
            resource_version: m.resource_version,
            create_time: &m.create_time,
            update_time: &m.update_time,
            data,
        }
    }
}

fn columns(kind: Kind) -> String {
    [&[COMMON_COLUMNS], kind.columns()].concat().join(", ")
}

/// Cluster-wide kinds have no namespace.
fn scope(kind: Kind, namespace: &str) -> &str {
    if kind.namespaced() { namespace } else { "" }
}

/// Truncated to the microseconds of timestamptz, so the `create_time` column
/// and the object agree.
fn now() -> Timestamp {
    let mut t = timestamp(SystemTime::now());
    t.nanos -= t.nanos % 1000;
    t
}

/// Gives `obj` the next resource version.
async fn stamp(conn: &mut PgConnection, obj: &mut AnyObject) -> Result<()> {
    obj.meta_mut().resource_version = sqlx::query_scalar("SELECT nextval('resource_version')").fetch_one(conn).await?;
    Ok(())
}

fn has_code(e: &sqlx::Error, codes: &[&str]) -> bool {
    e.as_database_error().and_then(|e| e.code()).is_some_and(|code| codes.contains(&&*code))
}

fn limit(n: usize) -> i64 {
    if n == 0 { DEFAULT_LIMIT as i64 } else { i64::try_from(n).unwrap_or(i64::MAX) }
}

#[async_trait]
impl Store for Postgres {
    async fn get(&self, kind: Kind, namespace: &str, name: &str) -> Result<AnyObject> {
        let sql = format!("SELECT data::text FROM {} WHERE namespace = $1 AND name = $2", kind.table());
        let data: Option<String> = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(scope(kind, namespace))
            .bind(name)
            .fetch_optional(&self.pool)
            .await?;
        Ok(kind.from_json(&data.ok_or(Error::NotFound)?)?)
    }

    async fn list(&self, kind: Kind, opts: &ListOptions) -> Result<Vec<AnyObject>> {
        let table = kind.table();
        let mut sql = QueryBuilder::new(format!("SELECT data::text FROM {table} WHERE true"));
        if !opts.namespace.is_empty() {
            sql.push(" AND namespace = ").push_bind(&opts.namespace);
        }
        if !opts.selector.is_empty() {
            sql.push(" AND labels @> ").push_bind(Json(&opts.selector));
        }
        for (column, value) in &opts.fields {
            if !kind.columns().contains(column) {
                return Ok(Vec::new()); // like ListOptions::matches
            }
            sql.push(format!(" AND {column} = (SELECT {column} FROM jsonb_populate_record(NULL::{table}, "))
                .push_bind(Json(BTreeMap::from([(column, value)])))
                .push("))");
        }
        sql.push(" ORDER BY namespace, name");
        let rows: Vec<String> = match sql.build_query_scalar().fetch_all(&self.pool).await {
            // A value an enum or bigint column cannot hold matches nothing.
            Err(e) if has_code(&e, &["22P02", "22003"]) => return Ok(Vec::new()),
            r => r?,
        };
        Ok(rows.iter().map(|data| kind.from_json(data)).collect::<Result<_, _>>()?)
    }

    async fn create(&self, mut obj: AnyObject, request_id: &str) -> Result<AnyObject> {
        let (kind, now) = (obj.kind(), now());
        let meta = obj.meta_mut();
        meta.namespace = scope(kind, &meta.namespace).to_owned();
        meta.id = new_id(kind.prefix());
        meta.create_time = now.clone().into();
        meta.update_time = now.into();

        let mut tx = self.pool.begin().await?;
        stamp(&mut tx, &mut obj).await?;
        if !request_id.is_empty() {
            // Inserted before the object: a concurrent retry blocks here until
            // this transaction ends, then replays its result.
            let sql = "INSERT INTO request_ids (tbl, request_id, object) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING";
            let inserted = sqlx::query(sql).bind(kind.table()).bind(request_id).bind(Json(&obj));
            if inserted.execute(&mut *tx).await?.rows_affected() == 0 {
                let sql = "SELECT object::text FROM request_ids WHERE tbl = $1 AND request_id = $2";
                let created: String =
                    sqlx::query_scalar(sql).bind(kind.table()).bind(request_id).fetch_one(&mut *tx).await?;
                return Ok(kind.from_json(&created)?);
            }
        }
        let (table, columns) = (kind.table(), columns(kind));
        let sql =
            format!("INSERT INTO {table} ({columns}) SELECT {columns} FROM jsonb_populate_record(NULL::{table}, $1)");
        match sqlx::query(AssertSqlSafe(sql)).bind(Json(Row::new(&obj))).execute(&mut *tx).await {
            Err(e) if has_code(&e, &["23505"]) => return Err(Error::Exists),
            r => r?,
        };
        notify::send(&mut tx, EventType::Added, &obj).await?;
        tx.commit().await?;
        Ok(obj)
    }

    async fn update(&self, mut obj: AnyObject) -> Result<AnyObject> {
        let kind = obj.kind();
        let table = kind.table();
        let meta = obj.meta_mut();
        meta.namespace = scope(kind, &meta.namespace).to_owned();

        let mut tx = self.pool.begin().await?;
        // The row lock orders concurrent writers of one object, so their
        // resource versions grow in commit order.
        let sql = format!(
            "SELECT id, resource_version, create_time FROM {table} WHERE namespace = $1 AND name = $2 FOR UPDATE"
        );
        let old: Option<(String, i64, OffsetDateTime)> =
            sqlx::query_as(AssertSqlSafe(sql)).bind(&meta.namespace).bind(&meta.name).fetch_optional(&mut *tx).await?;
        let (id, version, created) = old.ok_or(Error::NotFound)?;
        if meta.resource_version != 0 && meta.resource_version != version {
            return Err(Error::Conflict);
        }
        meta.id = id;
        meta.create_time = timestamp(created.into()).into();
        meta.update_time = now().into();
        stamp(&mut tx, &mut obj).await?;
        let columns = columns(kind);
        let sql = format!(
            "UPDATE {table} SET ({columns}) = (SELECT {columns} FROM jsonb_populate_record(NULL::{table}, $1)) \
             WHERE id = $2"
        );
        sqlx::query(AssertSqlSafe(sql)).bind(Json(Row::new(&obj))).bind(&obj.meta().id).execute(&mut *tx).await?;
        notify::send(&mut tx, EventType::Modified, &obj).await?;
        tx.commit().await?;
        Ok(obj)
    }

    async fn delete(&self, kind: Kind, namespace: &str, name: &str) -> Result<AnyObject> {
        let mut tx = self.pool.begin().await?;
        let sql = format!("DELETE FROM {} WHERE namespace = $1 AND name = $2 RETURNING data::text", kind.table());
        let data: Option<String> = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(scope(kind, namespace))
            .bind(name)
            .fetch_optional(&mut *tx)
            .await?;
        let mut obj = kind.from_json(&data.ok_or(Error::NotFound)?)?;
        stamp(&mut tx, &mut obj).await?;
        notify::send(&mut tx, EventType::Deleted, &obj).await?;
        tx.commit().await?;
        Ok(obj)
    }

    fn subscribe(&self) -> Subscription<Event> {
        self.broker.subscribe()
    }

    async fn next(&self, counter: &str) -> Result<i64> {
        let sql = "INSERT INTO counters (name, value) VALUES ($1, 1)
            ON CONFLICT (name) DO UPDATE SET value = counters.value + 1
            RETURNING value";
        Ok(sqlx::query_scalar(sql).bind(counter).fetch_one(&self.pool).await?)
    }

    async fn set_key(&self, key: &str, value: &[u8], ttl: Option<Duration>) -> Result<()> {
        sqlx::query("DELETE FROM keys WHERE expire_time <= now()").execute(&self.pool).await?;
        // Without a ttl the sum is NULL: no expiry.
        let sql = "INSERT INTO keys (key, value, expire_time) VALUES ($1, $2, now() + make_interval(secs => $3))
            ON CONFLICT (key) DO UPDATE SET value = excluded.value, expire_time = excluded.expire_time";
        sqlx::query(sql).bind(key).bind(value).bind(ttl.map(|t| t.as_secs_f64())).execute(&self.pool).await?;
        Ok(())
    }

    async fn list_keys(&self, prefix: &str) -> Result<BTreeMap<String, Vec<u8>>> {
        let sql = "SELECT key, value FROM keys
            WHERE starts_with(key, $1) AND (expire_time IS NULL OR expire_time > now())";
        let rows: Vec<(String, Vec<u8>)> = sqlx::query_as(sql).bind(prefix).fetch_all(&self.pool).await?;
        Ok(rows.into_iter().collect())
    }

    async fn delete_key(&self, key: &str) -> Result<()> {
        sqlx::query("DELETE FROM keys WHERE key = $1").bind(key).execute(&self.pool).await?;
        Ok(())
    }

    async fn acquire_lease(&self, name: &str, holder: &str, ttl: Duration) -> Result<String> {
        // Returns no row when another holder's lease is still valid.
        let sql = "INSERT INTO leases (name, holder, expire_time)
            VALUES ($1, $2, now() + make_interval(secs => $3))
            ON CONFLICT (name) DO UPDATE SET holder = excluded.holder, expire_time = excluded.expire_time
            WHERE leases.holder = excluded.holder OR leases.expire_time <= now()
            RETURNING holder";
        let acquired = sqlx::query_scalar(sql).bind(name).bind(holder).bind(ttl.as_secs_f64());
        if let Some(holder) = acquired.fetch_optional(&self.pool).await? {
            return Ok(holder);
        }
        Ok(sqlx::query_scalar("SELECT holder FROM leases WHERE name = $1").bind(name).fetch_one(&self.pool).await?)
    }

    async fn append_audit(&self, entry: v1::AuditEntry) -> Result<()> {
        let sql = "INSERT INTO audit_log (time, subject, entry)
            SELECT coalesce((e ->> 'time')::timestamptz, 'epoch'), coalesce(e #>> '{subject,name}', ''), e
            FROM (SELECT $1::jsonb) AS entry (e)";
        sqlx::query(sql).bind(Json(entry)).execute(&self.pool).await?;
        Ok(())
    }

    async fn list_audit(&self, subject: &str, max: usize) -> Result<Vec<v1::AuditEntry>> {
        let sql = "SELECT entry::text FROM audit_log WHERE $1 = '' OR subject = $1 ORDER BY seq DESC LIMIT $2";
        let rows: Vec<String> = sqlx::query_scalar(sql).bind(subject).bind(limit(max)).fetch_all(&self.pool).await?;
        Ok(rows.iter().map(|e| from_json(e)).collect::<Result<_, _>>()?)
    }

    async fn append_flows(&self, flows: Vec<v1::Flow>) -> Result<()> {
        sqlx::query("DELETE FROM flows WHERE end_time < now() - interval '1 hour'").execute(&self.pool).await?;
        let sql = "INSERT INTO flows (end_time, namespace, container, node, flow)
            SELECT coalesce((f ->> 'endTime')::timestamptz, 'epoch'), coalesce(f ->> 'namespace', ''),
                coalesce(f ->> 'container', ''), coalesce(f ->> 'node', ''), f
            FROM jsonb_array_elements($1) WITH ORDINALITY AS flow (f, i) ORDER BY i";
        sqlx::query(sql).bind(Json(flows)).execute(&self.pool).await?;
        Ok(())
    }

    async fn list_flows(&self, req: &v1::FlowsRequest) -> Result<Vec<v1::Flow>> {
        let sql = "SELECT flow::text FROM flows
            WHERE ($1 = '' OR namespace = $1) AND ($2 = '' OR container = $2) AND ($3 = '' OR node = $3)
            ORDER BY seq DESC LIMIT $4";
        let rows: Vec<String> = sqlx::query_scalar(sql)
            .bind(&req.namespace)
            .bind(&req.container)
            .bind(&req.node)
            .bind(limit(req.limit.max(0) as usize))
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.iter().map(|f| from_json(f)).collect::<Result<_, _>>()?)
    }

    fn close(&self) {
        self.listener.abort();
        // Marks the pool closed; its idle connections end when it is dropped.
        drop(self.pool.close());
        self.broker.close_all();
    }
}
