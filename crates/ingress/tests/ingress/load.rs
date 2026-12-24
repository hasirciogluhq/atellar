//! Measures an ingress binary under load.

use std::net::{IpAddr, SocketAddr};
use std::process::Stdio;
use std::time::{Duration, Instant};

use axum::http::header::HOST;
use axum::http::{Request, StatusCode};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::client::conn::{http1, http2};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::process::Command;
use tokio::task::JoinSet;

use crate::harness::{Manager, backend, connect, free_addr, wait_for};
use crate::{HOST_NAME, http_route, serve_tcp};

const WARM_UP: Duration = Duration::from_secs(2);
const RUN: Duration = Duration::from_secs(8);

/// Prints requests per second and latencies of `$ATELLAR_BINARY ingress run`
/// for a small answer:
///
/// ```sh
/// ATELLAR_BINARY=target/release/atellar cargo test --release -p atellar-ingress load -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a benchmark"]
async fn load() {
    let node: IpAddr = "127.0.9.7".parse().unwrap();
    let manager = Manager::default();
    manager.start_node(node).await;
    manager.put_certificate(HOST_NAME);
    let web = serve_tcp(|tcp| async {
        let answer = hyper::service::service_fn(async |_| {
            Ok::<_, std::convert::Infallible>(hyper::Response::new("x".repeat(1024)))
        });
        tcp.set_nodelay(true).unwrap();
        // Ends with the client.
        let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(tcp), answer).await;
    })
    .await;
    manager.put_route(http_route("web/site", "/", vec![backend(node, web)]));
    let workload = manager.start().await;
    let (http, https) = (free_addr().await, free_addr().await);
    let _ingress = Command::new(std::env::var("ATELLAR_BINARY").unwrap())
        .args(["ingress", "run", "--http", &http.to_string(), "--https", &https.to_string()])
        .env("ATELLAR_MANAGER", workload.manager)
        .env("ATELLAR_TOKEN", "t")
        .env("ATELLAR_CA", workload.ca_pem)
        .env("ATELLAR_NODE", workload.node)
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let tls = manager.client("h2");
    wait_for("ingress", Duration::from_secs(20), async || connect(&tls, https, HOST_NAME).await.ok()).await;

    for (alpn, connections, streams) in [("http/1.1", 64, 1), ("h2", 8, 16)] {
        let mut latencies = run(&manager, https, alpn, connections, streams).await;
        latencies.sort_unstable();
        let at = |quantile: f64| latencies[(latencies.len() as f64 * quantile) as usize];
        println!(
            "{alpn}, {connections} connections, {streams} requests at a time: {:.0} requests/s, p50 {:.2?}, p99 {:.2?}",
            latencies.len() as f64 / RUN.as_secs_f64(),
            at(0.5),
            at(0.99),
        );
    }
}

/// The latency of every request after the warm-up.
async fn run(manager: &Manager, https: SocketAddr, alpn: &str, connections: usize, streams: usize) -> Vec<Duration> {
    let tls = manager.client(alpn);
    let mut clients = JoinSet::new();
    let start = Instant::now() + WARM_UP;
    for _ in 0..connections {
        let tls = TokioIo::new(connect(&tls, https, HOST_NAME).await.unwrap());
        if alpn == "h2" {
            let (sender, connection) = http2::handshake(TokioExecutor::new(), tls).await.unwrap();
            tokio::spawn(connection);
            for _ in 0..streams {
                clients.spawn(requests(Sender::Http2(sender.clone()), start));
            }
        } else {
            let (sender, connection) = http1::handshake(tls).await.unwrap();
            tokio::spawn(connection);
            clients.spawn(requests(Sender::Http1(sender), start));
        }
    }
    clients.join_all().await.concat()
}

enum Sender {
    Http1(http1::SendRequest<Empty<Bytes>>),
    Http2(http2::SendRequest<Empty<Bytes>>),
}

/// Sends one request after the other and returns the latencies of those after
/// `start`.
async fn requests(mut sender: Sender, start: Instant) -> Vec<Duration> {
    let mut latencies = Vec::new();
    while start.elapsed() < RUN {
        let sent = Instant::now();
        let response = match &mut sender {
            Sender::Http1(sender) => {
                sender.ready().await.unwrap();
                sender.send_request(Request::get("/").header(HOST, HOST_NAME).body(Empty::new()).unwrap()).await
            }
            Sender::Http2(sender) => {
                let uri = format!("https://{HOST_NAME}/");
                sender.send_request(Request::get(uri).body(Empty::new()).unwrap()).await
            }
        };
        let response = response.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.into_body().collect().await.unwrap().to_bytes().len(), 1024);
        if sent >= start {
            latencies.push(sent.elapsed());
        }
    }
    latencies
}
