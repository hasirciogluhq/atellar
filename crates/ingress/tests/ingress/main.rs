//! Drives an ingress from outside: clients on one side, a Manager and nodes
//! with backends on the other.
#![cfg(target_os = "linux")]

mod harness;
mod load;
mod options;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Result;
use atellar_api::{resource, v1};
use atellar_ingress::{AcmeConfig, Config};
use atellar_pki::{Identity, Kind};
use atellar_stream::key;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{CONNECTION, COOKIE, FORWARDED, LOCATION, UPGRADE};
use axum::http::{Method, StatusCode, Version};
use axum::response::Response;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::harness::{Manager, backend, connect, free_addr, wait_for};

const HOST_NAME: &str = "app.test";
const LONG: Duration = Duration::from_secs(20);

struct Ingress {
    manager: Manager,
    http: SocketAddr,
    https: SocketAddr,
    metrics: SocketAddr,
    shutdown: CancellationToken,
    task: AbortOnDropHandle<Result<()>>,
}

impl Ingress {
    /// Starts an ingress and waits until it serves.
    async fn start(manager: Manager, acme: AcmeConfig, http: SocketAddr, https: SocketAddr) -> Self {
        let workload = manager.start().await;
        let metrics = free_addr().await;
        let [http_addr, https_addr, metrics_addr] = [http, https, metrics].map(|a| a.to_string());
        let config = Config { http: http_addr, https: https_addr, metrics: metrics_addr, acme, workload };
        let shutdown = CancellationToken::new();
        let task = AbortOnDropHandle::new(tokio::spawn(atellar_ingress::run(config, shutdown.clone())));
        wait_for("https listener", LONG, async || TcpStream::connect(https).await.ok()).await;
        Self { manager, http, https, metrics, shutdown, task }
    }

    /// Starts an ingress with `routes` to one node, and a certificate for
    /// [`HOST_NAME`]. Tests run at the same time, so each has its own node.
    async fn with_routes(node: IpAddr, routes: impl IntoIterator<Item = v1::IngressRoute>) -> Self {
        let manager = Manager::default();
        manager.start_node(node).await;
        manager.put_certificate(HOST_NAME);
        routes.into_iter().for_each(|r| manager.put_route(r));
        // Nothing listens there: these tests need no ACME.
        let acme = AcmeConfig { directory: "https://127.0.0.1:1/dir".into(), email: String::new(), ca_pem: vec![] };
        let ingress = Self::start(manager, acme, free_addr().await, free_addr().await).await;
        wait_for("routes", LONG, async || ingress.connect("h2").await.ok()).await;
        ingress
    }

    async fn connect(&self, alpn: &str) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
        connect(&self.manager.client(alpn), self.https, HOST_NAME).await
    }

    /// Sends one request over a new HTTP/2 connection.
    async fn request(&self, request: http::request::Builder, body: impl Into<Bytes>) -> Response<String> {
        let tls = self.connect("h2").await.unwrap();
        let (mut sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await.unwrap();
        let _connection = AbortOnDropHandle::new(tokio::spawn(connection));
        let response = sender.send_request(request.body(Full::new(body.into())).unwrap()).await.unwrap();
        assert_eq!(response.version(), Version::HTTP_2);
        let (head, body) = response.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        Response::from_parts(head, String::from_utf8(body.into()).unwrap())
    }

    async fn send(&self, request: http::request::Builder, body: impl Into<Bytes>) -> (StatusCode, String) {
        let response = self.request(request, body).await;
        (response.status(), response.into_body())
    }

    async fn get(&self, path: &str) -> (StatusCode, String) {
        self.send(http::Request::get(format!("https://{HOST_NAME}{path}")), "").await
    }
}

fn http_route(name: &str, path: &str, backends: Vec<v1::IngressBackend>) -> v1::IngressRoute {
    v1::IngressRoute {
        name: name.into(),
        protocol: v1::IngressProtocol::Http.into(),
        host: HOST_NAME.into(),
        path: path.into(),
        backends,
        ..Default::default()
    }
}

fn tcp_route(port: u16, proxy_protocol: bool, backend: v1::IngressBackend) -> v1::IngressRoute {
    v1::IngressRoute {
        name: "db/pg".into(),
        protocol: v1::IngressProtocol::Tcp.into(),
        port: port.into(),
        proxy_protocol,
        backends: vec![backend],
        ..Default::default()
    }
}

/// Serves connections to a new listener with `serve`.
async fn serve_tcp<F: Future<Output: Send> + Send + 'static>(serve: fn(TcpStream) -> F) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            tokio::spawn(serve(tcp));
        }
    });
    addr
}

async fn start_web() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, axum::Router::new().fallback(web)).await });
    addr
}

async fn web(mut request: Request) -> Response {
    let header = |name: &str| {
        let values = request.headers().get_all(name).iter();
        values.map(|v| v.to_str().unwrap()).collect::<Vec<_>>().join("|")
    };
    let path = request.uri().path();
    let answer = match path {
        "/slow" => {
            sleep(Duration::from_secs(2)).await;
            "slow".into()
        }
        "/headers" => {
            let names = [
                "host",
                "cookie",
                "forwarded",
                "x-real-ip",
                "x_forwarded_for",
                "x-forwarded-prefix",
                "connection",
                "x-hop",
                "te",
            ];
            let forwarded = ["x-forwarded-for", "x-forwarded-host", "x-forwarded-proto"];
            names.iter().chain(&forwarded).map(|name| format!("{name}={}\n", header(name))).collect()
        }
        "/upload" => {
            let body = request.into_body().collect().await.unwrap().to_bytes();
            format!("{} {}", body.len(), body.iter().map(|b| u64::from(*b)).sum::<u64>())
        }
        "/ws" if !header("upgrade").is_empty() => {
            let upgrade = hyper::upgrade::on(&mut request);
            tokio::spawn(async move {
                let mut io = TokioIo::new(upgrade.await.unwrap());
                let mut buf = [0; 64];
                while let Ok(n @ 1..) = io.read(&mut buf).await {
                    io.write_all(&buf[..n]).await.unwrap();
                }
            });
            let switching = Response::builder().status(StatusCode::SWITCHING_PROTOCOLS);
            return switching.header(CONNECTION, "Upgrade").header(UPGRADE, "echo").body(Body::empty()).unwrap();
        }
        "/ws" => format!("{} {path} upgrade={}\n", header("host"), header("upgrade")),
        _ => format!("{} {path} {}", header("host"), header("x-forwarded-proto")),
    };
    Response::builder().header("server", "web").body(answer.into()).unwrap()
}

#[tokio::test]
async fn proxies_https() {
    let node: IpAddr = "127.0.9.1".parse().unwrap();
    let web = vec![backend(node, start_web().await)];
    let slow = v1::IngressRoute { timeout_seconds: 1, ..http_route("web/slow", "/slow", web.clone()) };
    let ingress = Ingress::with_routes(node, [http_route("web/site", "/", web), slow]).await;

    assert_eq!(ingress.get("/hello").await, (StatusCode::OK, "app.test /hello https".into()));
    assert_eq!(ingress.get("/slow").await.0, StatusCode::GATEWAY_TIMEOUT);
    let upload = vec![3; 3 << 20];
    let request = http::Request::post("https://app.test/upload");
    assert_eq!(ingress.send(request, upload).await, (StatusCode::OK, format!("{} {}", 3 << 20, 9 << 20)));

    // The client's claims about itself are dropped, split cookies joined.
    let request = http::Request::get("https://app.test/headers")
        .header(FORWARDED, "for=1.2.3.4")
        .header("x-forwarded-for", "1.2.3.4")
        .header("x-forwarded-host", "evil.test")
        .header("x-forwarded-proto", "http")
        .header("x_forwarded_for", "1.2.3.4")
        .header("x-forwarded-prefix", "//evil.test")
        .header("x-real-ip", "1.2.3.4")
        .header(COOKIE, "a=1")
        .header(COOKIE, "b=2");
    let want = "host=app.test\ncookie=a=1; b=2\nforwarded=\nx-real-ip=\nx_forwarded_for=\nx-forwarded-prefix=\nconnection=\nx-hop=\nte=\n\
                x-forwarded-for=127.0.0.1\nx-forwarded-host=app.test\nx-forwarded-proto=https\n";
    assert_eq!(ingress.send(request, "").await, (StatusCode::OK, want.into()));

    // Without a certificate there is no handshake.
    assert!(connect(&ingress.manager.client("h2"), ingress.https, "nope.test").await.is_err());
}

#[tokio::test]
async fn proxies_http1_and_upgrades() {
    let node: IpAddr = "127.0.9.2".parse().unwrap();
    let web = vec![backend(node, start_web().await)];
    let ingress = Ingress::with_routes(node, [http_route("web/site", "/", web)]).await;
    let mut client = ingress.connect("http/1.1").await.unwrap();
    // Headers that `Connection` lists end at the ingress.
    client
        .write_all(b"GET /headers HTTP/1.1\r\nHost: app.test\r\nConnection: x-hop\r\nX-Hop: 1\r\n\r\n")
        .await
        .unwrap();
    let response = read_until(&mut client, "x-forwarded-proto=https\n").await;
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n") && response.contains("\nx-hop=\n"), "{response}");

    // Not to HTTP/2, which would hide its requests from the ingress.
    client
        .write_all(b"GET /ws HTTP/1.1\r\nHost: app.test\r\nConnection: Upgrade\r\nUpgrade: h2c\r\n\r\n")
        .await
        .unwrap();
    let response = read_until(&mut client, "app.test /ws upgrade=\n").await;
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");

    // The same connection is upgraded.
    client
        .write_all(b"GET /ws HTTP/1.1\r\nHost: app.test\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n")
        .await
        .unwrap();
    let response = read_until(&mut client, "\r\n\r\n").await;
    assert!(response.starts_with("HTTP/1.1 101 ") && response.contains("Upgrade: echo\r\n"), "{response}");
    for text in ["ping", "pong"] {
        client.write_all(text.as_bytes()).await.unwrap();
        assert_eq!(read_until(&mut client, text).await, text);
    }
    // The end of the client ends the backend, and with it the connection.
    client.shutdown().await.unwrap();
    assert_eq!(timeout(LONG, client.read(&mut [0; 1])).await.unwrap().unwrap(), 0);
}

/// Reads until the text ends with `end`.
async fn read_until(stream: &mut (impl AsyncReadExt + Unpin), end: &str) -> String {
    let mut text = Vec::new();
    while !text.ends_with(end.as_bytes()) {
        let byte = timeout(LONG, stream.read_u8()).await.expect("no answer");
        text.push(byte.unwrap_or_else(|e| panic!("{e} after {}", String::from_utf8_lossy(&text))));
    }
    String::from_utf8(text).unwrap()
}

#[tokio::test]
async fn answers_plain_http_and_validators() {
    let node: IpAddr = "127.0.9.3".parse().unwrap();
    let ingress = Ingress::with_routes(node, []).await;
    // The certificate of a TLS-ALPN-01 challenge, from the test CA so that the
    // client accepts it.
    let issued = ingress.manager.pki.issue(&Identity::new(Kind::Manager, "eu", "x").with_sans(["alpn.test"]));
    let challenge = v1::AcmeChallenge {
        token: "tok".into(),
        key_authorization: "tok.thumb".into(),
        host: "alpn.test".into(),
        cert_pem: issued.cert_pem.clone(),
        key_pem: issued.key_pem,
        ..Default::default()
    };
    ingress.manager.feed.put(&key("acme_challenges", "tok"), resource(challenge));
    let validator = ingress.manager.client("acme-tls/1");
    let tls = wait_for("challenge", LONG, async || connect(&validator, ingress.https, "alpn.test").await.ok()).await;
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"acme-tls/1"[..]));
    assert!(connect(&ingress.manager.client("h2"), ingress.https, "alpn.test").await.is_err());

    let mut client = TcpStream::connect(ingress.http).await.unwrap();
    client.write_all(b"GET /.well-known/acme-challenge/tok HTTP/1.1\r\nHost: alpn.test\r\n\r\n").await.unwrap();
    assert!(read_until(&mut client, "tok.thumb").await.starts_with("HTTP/1.1 200 OK\r\n"));
    client.write_all(b"GET /x?y=1 HTTP/1.1\r\nHost: app.test:80\r\n\r\n").await.unwrap();
    let response = read_until(&mut client, "\r\n\r\n").await;
    let location = format!("{LOCATION}: https://app.test/x?y=1\r\n");
    assert!(response.starts_with("HTTP/1.1 308 ") && response.to_lowercase().contains(&location), "{response}");
}

#[tokio::test]
async fn retries_only_what_is_safe() {
    static POSTS: AtomicUsize = AtomicUsize::new(0);
    // Answers one request per connection and drops the connection at the next,
    // like a server that closes an idle connection.
    let flaky = serve_tcp(|mut tcp| async move {
        for answer in [&b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"[..], b""] {
            let head = read_until(&mut tcp, "\r\n\r\n").await;
            POSTS.fetch_add(usize::from(head.starts_with("POST")), Ordering::Relaxed);
            tcp.write_all(answer).await.unwrap();
        }
    })
    .await;
    let node: IpAddr = "127.0.9.4".parse().unwrap();
    // Nothing listens on the first two: no such node, no such container. Being
    // local they are always tried first.
    let gone = |node| v1::IngressBackend { local: true, ..backend(node, "127.0.0.1:1".parse().unwrap()) };
    let backends = vec![gone("127.0.9.200".parse().unwrap()), gone(node), backend(node, flaky)];
    let ingress = Ingress::with_routes(
        node,
        [
            http_route("web/site", "/", backends),
            http_route("web/down", "/down", vec![gone(node)]),
            http_route("web/none", "/none", vec![]),
        ],
    )
    .await;

    for _ in 0..10 {
        assert_eq!(ingress.get("/").await, (StatusCode::OK, "ok".into()));
    }
    assert_eq!(ingress.get("/down").await.0, StatusCode::BAD_GATEWAY);
    assert_eq!(ingress.get("/none").await.0, StatusCode::BAD_GATEWAY);

    // A backend may have acted on a POST, so it is never repeated.
    let mut sent = 0;
    wait_for("a POST on a used connection", LONG, async || {
        sent += 1;
        let request = http::Request::builder().method(Method::POST).uri("https://app.test/");
        (ingress.send(request, "").await.0 == StatusCode::BAD_GATEWAY).then_some(())
    })
    .await;
    assert_eq!(POSTS.load(Ordering::Relaxed), sent);
}

#[tokio::test]
async fn forwards_tcp() {
    let echo = serve_tcp(|mut tcp| async move {
        let (mut read, mut write) = tcp.split();
        tokio::io::copy(&mut read, &mut write).await.unwrap();
        write.write_all(b" end").await.unwrap();
    })
    .await;
    let node: IpAddr = "127.0.9.5".parse().unwrap();
    let port = free_addr().await.port();
    let ingress = Ingress::with_routes(node, [tcp_route(port, true, backend(node, echo))]).await;
    let connect = async || TcpStream::connect(("127.0.0.1", port)).await.ok();
    let mut client = wait_for("tcp listener", LONG, connect).await;

    let mut want = b"\r\n\r\n\0\r\nQUIT\n\x21\x11\0\x0c\x7f\0\0\x01\x7f\0\0\x01".to_vec();
    want.extend(client.local_addr().unwrap().port().to_be_bytes());
    want.extend(port.to_be_bytes());
    let mut header = vec![0; want.len()];
    timeout(LONG, client.read_exact(&mut header)).await.unwrap().unwrap();
    assert_eq!(header, want);

    // Without the route nobody new gets in; the open connection goes on, and
    // ends one direction at a time.
    ingress.manager.feed.delete(&key("ingress_routes", "db/pg"));
    wait_for("closed listener", LONG, async || connect().await.is_none().then_some(())).await;
    client.write_all(b"hello").await.unwrap();
    client.shutdown().await.unwrap();
    let mut rest = String::new();
    timeout(LONG, client.read_to_string(&mut rest)).await.unwrap().unwrap();
    assert_eq!(rest, "hello end");
}

#[tokio::test]
async fn finishes_requests_on_shutdown() {
    let node: IpAddr = "127.0.9.6".parse().unwrap();
    let web = vec![backend(node, start_web().await)];
    let ingress = Ingress::with_routes(node, [http_route("web/site", "/", web)]).await;
    let (response, ()) = tokio::join!(ingress.get("/slow"), async {
        sleep(Duration::from_millis(500)).await;
        ingress.shutdown.cancel();
        wait_for("closed listener", LONG, async || TcpStream::connect(ingress.https).await.err()).await;
    });
    assert_eq!(response, (StatusCode::OK, "slow".into()));
    timeout(LONG, ingress.task).await.unwrap().unwrap().unwrap();
}

/// Runs an order against an ACME server and serves the certificate. With
/// Pebble skipping validation:
///
/// ```sh
/// docker run --rm -d --name atellar-pebble -e PEBBLE_VA_ALWAYS_VALID=1 -e PEBBLE_VA_NOSLEEP=1 \
///   -p 14000:14000 ghcr.io/letsencrypt/pebble:2.10.3
/// docker cp atellar-pebble:/test/certs/pebble.minica.pem /tmp/pebble.pem
/// ATELLAR_TEST_ACME_DIRECTORY=https://localhost:14000/dir ATELLAR_TEST_ACME_CA=/tmp/pebble.pem \
///   cargo test -p atellar-ingress obtains_certificates -- --ignored
/// ```
///
/// For real validation run Pebble with a `-dnsserver` that resolves every name
/// to this machine, and set `ATELLAR_TEST_ACME_HTTP` and
/// `ATELLAR_TEST_ACME_HTTPS` to the addresses of its `httpPort` and `tlsPort`.
#[tokio::test]
#[ignore = "needs an ACME server"]
async fn obtains_certificates() {
    const SHOP: &str = "shop.atellar.test";
    let var = |name: &str| std::env::var(name).ok();
    let addr = async |name| match var(name) {
        Some(addr) => addr.parse().unwrap(),
        None => free_addr().await,
    };
    let acme = AcmeConfig {
        directory: var("ATELLAR_TEST_ACME_DIRECTORY").unwrap(),
        email: "ops@atellar.test".into(),
        ca_pem: std::fs::read(var("ATELLAR_TEST_ACME_CA").unwrap()).unwrap(),
    };
    let manager = Manager::default();
    manager.put_route(v1::IngressRoute { host: SHOP.into(), ..http_route("web/shop", "/", vec![]) });
    let (http, https) = (addr("ATELLAR_TEST_ACME_HTTP").await, addr("ATELLAR_TEST_ACME_HTTPS").await);
    let ingress = Ingress::start(manager, acme, http, https).await;

    let feed = &ingress.manager.feed;
    let stored = wait_for("certificate", Duration::from_secs(180), async || feed.get(&key("certificates", SHOP))).await;
    let Some(v1::__buffa::oneof::resource::Kind::Certificate(stored)) = &stored.kind else { panic!("{stored:?}") };
    let chain = atellar_pki::certified_key(&stored.cert_pem, &stored.key_pem).unwrap().cert;
    assert!(chain.len() > 1);

    // A client that trusts the issuer gets the certificate.
    let mut roots = rustls::RootCertStore::empty();
    roots.add(chain[1].clone()).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let client = Arc::new(config).into();
    let tls = wait_for("served certificate", LONG, async || connect(&client, https, SHOP).await.ok()).await;
    assert_eq!(tls.get_ref().1.peer_certificates().unwrap()[0], chain[0]);

    // The challenges of the order are gone.
    let [published, removed] =
        [&ingress.manager.published, &ingress.manager.removed].map(|t| t.lock().unwrap().clone());
    assert!(!published.is_empty());
    assert_eq!(published, removed);
}
