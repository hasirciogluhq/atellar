//! What the ingress counts for each Ingress: Prometheus metrics and the access
//! log.

use std::collections::BTreeMap;
use std::fmt;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use arc_swap::ArcSwap;
use http::header::CONTENT_TYPE;
use http::{HeaderValue, Method, Request, Response, StatusCode};
use prometheus_client::collector::Collector;
use prometheus_client::encoding::{DescriptorEncoder, EncodeMetric, NoLabelSet};
use prometheus_client::metrics::MetricType;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::registry::Registry;
use tokio::net::TcpStream;
use tokio::time::{Instant, sleep};

use crate::connections::{Protocol, Tasks, accept, serve_http};
use crate::http::{Body, not_found, status};
use crate::options::Options;
use crate::table::Table;

/// Seconds, from a fast answer to a long download.
const BUCKETS: [f64; 12] = [0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 5.0, 30.0];
const RETRY: Duration = Duration::from_secs(10);
/// What nginx logs for a client that went away before its answer.
const CLIENT_GONE: u16 = 499;

/// The metrics of one Ingress.
#[derive(Debug)]
pub struct Stats {
    /// By the status of the answer.
    requests: Mutex<BTreeMap<u16, u64>>,
    seconds: Histogram,
    connections: Gauge,
}

impl Default for Stats {
    fn default() -> Self {
        Self { requests: Mutex::default(), seconds: Histogram::new(BUCKETS), connections: Gauge::default() }
    }
}

/// A client connection that counts for an Ingress while it is open.
pub struct Open(Arc<Stats>);

impl Open {
    pub fn new(stats: &Arc<Stats>) -> Self {
        stats.connections.inc();
        Self(stats.clone())
    }

    pub fn is_for(&self, stats: &Arc<Stats>) -> bool {
        Arc::ptr_eq(&self.0, stats)
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        self.0.connections.dec();
    }
}

/// One request, counted and logged when its answer was sent or given up.
pub struct Record {
    options: Arc<Options>,
    start: Instant,
    status: u16,
    /// Of the answer's body.
    pub bytes: u64,
    /// Only for the access log.
    request: Option<Box<Logged>>,
}

struct Logged {
    client: IpAddr,
    method: Method,
    host: String,
    path: String,
}

impl Record {
    pub fn new<B>(options: &Arc<Options>, request: &Request<B>, host: &str, client: IpAddr) -> Self {
        let logged = || {
            // Queries often hold what does not belong into logs.
            let (method, path) = (request.method().clone(), request.uri().path().to_owned());
            Box::new(Logged { client, method, host: host.to_owned(), path })
        };
        Self {
            options: options.clone(),
            start: Instant::now(),
            status: CLIENT_GONE,
            bytes: 0,
            request: options.access_log.then(logged),
        }
    }

    pub fn answered(&mut self, status: StatusCode) {
        self.status = status.as_u16();
    }
}

impl Drop for Record {
    fn drop(&mut self) {
        let (seconds, stats) = (self.start.elapsed().as_secs_f64(), &self.options.stats);
        *stats.requests.lock().unwrap_or_else(PoisonError::into_inner).entry(self.status).or_default() += 1;
        stats.seconds.observe(seconds);
        if let Some(r) = &self.request {
            tracing::info!(
                target: "atellar_ingress::access",
                ingress = self.options.name,
                client = %r.client,
                method = %r.method,
                host = r.host,
                path = r.path,
                status = self.status,
                bytes = self.bytes,
                seconds,
                "request"
            );
        }
    }
}

/// The metrics of the Ingresses in the current table.
struct Current(Arc<ArcSwap<Table>>);

impl fmt::Debug for Current {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Current")
    }
}

impl Collector for Current {
    fn encode(&self, mut encoder: DescriptorEncoder<'_>) -> fmt::Result {
        let table = self.0.load();
        let label = |options: &Arc<Options>| ("ingress", options.name.clone());
        let mut metric = encoder.encode_descriptor(
            "atellar_ingress_requests",
            "Requests answered, by status",
            None,
            MetricType::Counter,
        )?;
        for options in table.ingresses.values() {
            let requests = options.stats.requests.lock().unwrap_or_else(PoisonError::into_inner).clone();
            for (status, n) in requests {
                let labels = [label(options), ("status", status.to_string())];
                metric.encode_family(&labels)?.encode_counter::<NoLabelSet, _, u64>(&n, None)?;
            }
        }
        let mut metric = encoder.encode_descriptor(
            "atellar_ingress_request_duration_seconds",
            "Time from the request to the end of its answer",
            None,
            MetricType::Histogram,
        )?;
        for options in table.ingresses.values() {
            options.stats.seconds.encode(metric.encode_family(&[label(options)])?)?;
        }
        let mut metric = encoder.encode_descriptor(
            "atellar_ingress_open_connections",
            "Open client connections; one that carried requests of several Ingresses counts for the last",
            None,
            MetricType::Gauge,
        )?;
        for options in table.ingresses.values() {
            options.stats.connections.encode(metric.encode_family(&[label(options)])?)?;
        }
        Ok(())
    }
}

/// Serves `/metrics`. Traffic does not depend on it: an address that cannot be
/// opened, such as that of a backbone interface that is not up yet, is tried
/// again.
pub async fn serve(addr: &str, table: &Arc<ArcSwap<Table>>, tasks: &Tasks) -> ! {
    loop {
        match atellar_pki::listen(addr).await {
            Ok(listener) => accept(listener, tasks, |tcp, _| answer(tcp, table.clone(), tasks.clone())).await,
            Err(e) => tracing::warn!("ingress: metrics: {e:#}"),
        }
        sleep(RETRY).await;
    }
}

async fn answer(tcp: TcpStream, table: Arc<ArcSwap<Table>>, tasks: Tasks) {
    serve_http(tcp, Protocol::Http1, &tasks, |request| {
        let response = if request.uri().path() == "/metrics" { scrape(&table) } else { not_found() };
        async { response }
    })
    .await;
}

fn scrape(table: &Arc<ArcSwap<Table>>) -> Response<Body> {
    let mut registry = Registry::default();
    registry.register_collector(Box::new(Current(table.clone())));
    let mut text = String::new();
    prometheus_client::encoding::text::encode(&mut text, &registry).expect("a string takes any text");
    let mut response = status(StatusCode::OK);
    *response.body_mut() = text.into();
    let ty = HeaderValue::from_static("application/openmetrics-text; version=1.0.0; charset=utf-8");
    response.headers_mut().insert(CONTENT_TYPE, ty);
    response
}
