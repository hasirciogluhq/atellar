use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow};
use atellar_api::Enumeration;
use atellar_api::v1::EventType;
use atellar_events::Broker;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sqlx::postgres::{PgConnectOptions, PgListener, PgPoolOptions};
use sqlx::{Executor, PgConnection, PgPool};
use tokio::time::{sleep, timeout};
use tracing::warn;

use super::ACQUIRE_TIMEOUT;
use crate::{AnyObject, Event, Kind, Result};

/// Keeps payloads under the 8000 byte NOTIFY limit; larger ones go through the
/// notifications table.
const NOTIFY_MAX: usize = 7900;
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
/// A silent listening connection is tested this often: one whose peer vanished
/// without closing it would otherwise look like a database without writes.
const PING_INTERVAL: Duration = Duration::from_secs(15);

/// The NOTIFY payload of one event. The field names are shared by every version
/// that uses the same database.
#[derive(Serialize, Deserialize)]
struct Payload<O> {
    #[serde(rename = "t")]
    table: String,
    #[serde(rename = "e")]
    ty: i32,
    #[serde(rename = "o")]
    object: O,
}

/// The NOTIFY payload naming the notifications row that holds a large event.
#[derive(Serialize, Deserialize)]
struct Overflow {
    #[serde(rename = "x")]
    id: Option<i64>,
}

/// Notifies every store of the schema once the transaction of `conn` commits.
/// The channel is the schema, so stores in different schemas of one database do
/// not receive each other's events.
pub(super) async fn send(conn: &mut PgConnection, ty: EventType, object: &AnyObject) -> Result<()> {
    let table = object.kind().table().to_owned();
    let mut payload = serde_json::to_string(&Payload { table, ty: ty.to_i32(), object })?;
    if payload.len() > NOTIFY_MAX {
        sqlx::query("DELETE FROM notifications WHERE create_time < now() - interval '5 minutes'")
            .execute(&mut *conn)
            .await?;
        let id = sqlx::query_scalar("INSERT INTO notifications (payload) VALUES ($1::jsonb) RETURNING id")
            .bind(payload)
            .fetch_one(&mut *conn)
            .await?;
        payload = serde_json::to_string(&Overflow { id: Some(id) })?;
    }
    sqlx::query("SELECT pg_notify(current_schema(), $1)").bind(payload).execute(conn).await?;
    Ok(())
}

/// Publishes the notifications of the schema to a broker.
pub(super) struct Listener {
    options: PgConnectOptions,
    conn: PgListener,
    /// Reads large events.
    pool: PgPool,
    broker: Arc<Broker<Event>>,
}

impl Listener {
    pub(super) async fn connect(
        options: &PgConnectOptions,
        pool: PgPool,
        broker: Arc<Broker<Event>>,
    ) -> anyhow::Result<Self> {
        Ok(Self { conn: listen(options).await?, options: options.clone(), pool, broker })
    }

    /// Runs until it is dropped, reconnecting on failure.
    pub(super) async fn run(mut self) {
        loop {
            let Err(error) = self.receive().await;
            warn!("store: event listener failed, reconnecting: {error:#}");
            self.conn = loop {
                sleep(RECONNECT_DELAY).await;
                match listen(&self.options).await {
                    Ok(conn) => break conn,
                    Err(error) => warn!("store: event listener reconnect failed: {error:#}"),
                }
            };
            // Events sent while nobody listened are lost; subscribers resync
            // from a fresh list. Closing only now also drops anyone who
            // subscribed during the gap.
            self.broker.close_all();
        }
    }

    async fn receive(&mut self) -> anyhow::Result<Infallible> {
        loop {
            let Ok(received) = timeout(PING_INTERVAL, self.conn.try_recv()).await else {
                timeout(PING_INTERVAL, self.conn.execute("SELECT 1")).await.context("ping")??;
                continue;
            };
            let notification = received?.ok_or_else(|| anyhow!("connection lost"))?;
            self.publish(notification.payload()).await?;
        }
    }

    async fn publish(&self, payload: &str) -> anyhow::Result<()> {
        let stored: String;
        let payload = match serde_json::from_str::<Overflow>(payload)?.id {
            Some(id) => {
                let sql = "SELECT payload::text FROM notifications WHERE id = $1";
                stored = sqlx::query_scalar(sql).bind(id).fetch_one(&self.pool).await?;
                &stored
            }
            None => payload,
        };
        let payload: Payload<&RawValue> = serde_json::from_str(payload)?;
        // A newer replica may write kinds and events this process does not know.
        let kind = Kind::ALL.iter().find(|k| k.table() == payload.table);
        if let (Some(&kind), Some(ty)) = (kind, EventType::from_i32(payload.ty)) {
            let object = kind.from_json(payload.object.get())?;
            self.broker.publish(Event { kind, ty, object: Some(object) });
        }
        Ok(())
    }
}

/// Opens a listening connection of its own, so it never waits for one of the
/// pool.
async fn listen(options: &PgConnectOptions) -> anyhow::Result<PgListener> {
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .max_lifetime(None)
        .idle_timeout(None)
        .acquire_timeout(ACQUIRE_TIMEOUT)
        .connect_lazy_with(options.clone());
    let mut conn = PgListener::connect_with(&pool).await.context("connect the event listener")?;
    conn.eager_reconnect(false);
    let channel: String = sqlx::query_scalar("SELECT current_schema()").fetch_one(&mut conn).await?;
    conn.listen(&channel).await?;
    Ok(conn)
}
