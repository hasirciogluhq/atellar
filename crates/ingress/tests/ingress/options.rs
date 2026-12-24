//! The options of an Ingress.

use std::io;
use std::sync::Mutex;
use std::time::Instant;

use atellar_api::v1::BackendProtocol;
use atellar_pki::testing::Pki;
use axum::http::header::{RETRY_AFTER, SET_COOKIE};
use futures::channel::mpsc;
use futures::{SinkExt, StreamExt};
use http_body_util::StreamBody;
use hyper::body::Frame;
use tokio::task::JoinSet;

use super::*;
use crate::harness::client;

/// A route of `ingress`, which gets the name `shop/<name>`.
fn route(name: &str, path: &str, ingress: &v1::Ingress, backends: Vec<v1::IngressBackend>) -> v1::IngressRoute {
    v1::IngressRoute {
        name: format!("shop/{name}"),
        protocol: v1::IngressProtocol::Http.into(),
        path: path.into(),
        ingress: ingress.clone().into(),
        backends,
        ..Default::default()
    }
}

fn on_host(ingress: v1::Ingress) -> v1::Ingress {
    v1::Ingress { host: HOST_NAME.into(), ..ingress }
}

/// Reads an HTTP/1 answer with a `Content-Length` or without a body.
async fn exchange(io: &mut (impl AsyncReadExt + AsyncWriteExt + Unpin), request: &str) -> (String, String) {
    io.write_all(request.as_bytes()).await.unwrap();
    let head = read_until(io, "\r\n\r\n").await.to_lowercase();
    let length =
        head.split_once("content-length: ").map_or(0, |(_, l)| l.split_once("\r\n").unwrap().0.parse().unwrap());
    let mut body = vec![0; length];
    timeout(LONG, io.read_exact(&mut body)).await.unwrap().unwrap();
    (head, String::from_utf8(body).unwrap())
}

/// An HTTP/2 server without TLS that sends back what it gets while it gets it,
/// then trailers, like a gRPC service. It takes 4 requests at a time.
async fn start_grpc() -> SocketAddr {
    serve_tcp(|tcp| async {
        let echo = hyper::service::service_fn(async |request: Request<hyper::body::Incoming>| {
            assert_eq!(request.version(), Version::HTTP_2);
            let te = request.headers().get("te").is_some_and(|te| te == "trailers");
            let authority = request.uri().authority().unwrap().to_string();
            let frames =
                request.into_body().into_data_stream().map(|data| Ok::<_, io::Error>(Frame::data(data.unwrap())));
            let trailers = async move {
                let trailers = [("grpc-status", "0"), ("got-te", if te { "trailers" } else { "" })];
                let trailers = trailers.map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap()));
                Ok(Frame::trailers(trailers.into_iter().collect()))
            };
            let body = StreamBody::new(frames.chain(futures::stream::once(trailers)));
            Response::builder().header("content-type", "application/grpc").header("x-authority", authority).body(body)
        });
        let mut builder = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
        let _ = builder.max_concurrent_streams(4).serve_connection(TokioIo::new(tcp), echo).await;
    })
    .await
}

#[tokio::test]
async fn proxies_grpc() {
    let node: IpAddr = "127.0.9.11".parse().unwrap();
    let options = on_host(v1::Ingress { backend_protocol: BackendProtocol::H2c.into(), ..Default::default() });
    let backends = vec![backend(node, start_grpc().await)];
    let ingress = Ingress::with_routes(node, [route("grpc", "/", &options, backends)]).await;

    let tls = ingress.connect("h2").await.unwrap();
    let (sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await.unwrap();
    let _connection = AbortOnDropHandle::new(tokio::spawn(connection));
    // More calls at a time than the backend takes on one connection.
    let mut calls = Vec::new();
    for _ in 0..13 {
        let (messages, body) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(1);
        let request = http::Request::post("https://app.test/shop.Orders/Watch").header("te", "trailers");
        let request = request.body(StreamBody::new(body)).unwrap();
        let response = timeout(LONG, sender.clone().send_request(request)).await.expect("no headers").unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-authority"], "app.test");
        calls.push((messages, response.into_body()));
    }
    for round in 0..3 {
        for (messages, answers) in &mut calls {
            let message = Bytes::from(format!("message {round}"));
            messages.send(Ok(Frame::data(message.clone()))).await.unwrap();
            let answer = timeout(LONG, answers.frame()).await.expect("no answer").unwrap().unwrap();
            assert_eq!(answer.into_data().unwrap(), message);
        }
    }
    for (messages, answers) in calls {
        drop(messages);
        let rest = answers.collect().await.unwrap();
        let trailers = rest.trailers().unwrap();
        assert_eq!(
            (&trailers["grpc-status"], &trailers["got-te"]),
            (&"0".parse().unwrap(), &"trailers".parse().unwrap())
        );
    }

    // An HTTP/1 client, whose wish to upgrade ends at the ingress.
    let mut client = ingress.connect("http/1.1").await.unwrap();
    let request = "POST /x HTTP/1.1\r\nHost: app.test\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\
                   Content-Length: 2\r\n\r\nhi";
    client.write_all(request.as_bytes()).await.unwrap();
    let answer = read_until(&mut client, "0\r\n\r\n").await;
    assert!(answer.starts_with("HTTP/1.1 200 ") && answer.contains("2\r\nhi\r\n"), "{answer}");
}

/// Serves [`web`] over TLS for `name` until the test ends.
async fn start_tls_web(pki: &Pki, name: &str) -> SocketAddr {
    let key_pair = pki.key_pair(&Identity::new(Kind::Hub, "", "web").with_sans([name]));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = axum::Router::new().fallback(web);
    tokio::spawn(async move { atellar_pki::serve(listener, router, &key_pair, CancellationToken::new()).await });
    addr
}

#[tokio::test]
async fn verifies_https_backends() {
    let node: IpAddr = "127.0.9.12".parse().unwrap();
    let (pki, other) = (Pki::default(), Pki::default());
    let backends = vec![backend(node, start_tls_web(&pki, "web.shop").await)];
    let options = |skip| {
        let backend_protocol = BackendProtocol::Https.into();
        on_host(v1::Ingress { backend_protocol, backend_skip_verify: skip, ..Default::default() })
    };
    let to = |path: &str, skip, ca: &str, name: &str| v1::IngressRoute {
        backend_ca_pem: ca.into(),
        backend_name: name.into(),
        ..route(&path[1..], path, &options(skip), backends.clone())
    };
    let ca = pki.ca.pem();
    let routes = [
        to("/good", false, ca, "web.shop"),
        to("/name", false, ca, "api.shop"),
        to("/ca", false, other.ca.pem(), "web.shop"),
        to("/none", false, "", "web.shop"),
        to("/skip", true, "", "api.shop"),
    ];
    let ingress = Ingress::with_routes(node, routes).await;
    // In two rounds: a refused connection is not kept for later.
    for _ in 0..2 {
        for (path, want) in [("/skip", 200), ("/good", 200), ("/name", 502), ("/ca", 502), ("/none", 502)] {
            assert_eq!(ingress.get(path).await.0, want, "{path}");
        }
    }
    let upload = ingress.send(http::Request::post("https://app.test/good/upload"), "abc").await;
    assert_eq!(upload, (StatusCode::OK, "app.test /good/upload https".into()));
}

#[tokio::test]
async fn passes_tls_through() {
    let node: IpAddr = "127.0.9.13".parse().unwrap();
    let pki = Pki::default();
    let options = |host: &str, allow: &[&str]| v1::Ingress {
        host: host.into(),
        tls_passthrough: true,
        allow_cidrs: allow.iter().map(|a| a.to_string()).collect(),
        ..Default::default()
    };
    let mut routes = Vec::new();
    for (name, host, allow, san) in [
        ("exact", "pass.test", &[][..], "pass.test"),
        ("wildcard", "*.wild.test", &["127.0.0.0/8"], "a.wild.test"),
        ("closed", "closed.test", &["192.0.2.0/24"], "closed.test"),
    ] {
        let backends = vec![backend(node, start_tls_web(&pki, san).await)];
        routes.push(route(name, "/", &options(host, allow), backends));
    }
    let site = v1::Ingress { hosts: vec![HOST_NAME.into(), "own.wild.test".into()], ..Default::default() };
    routes.push(route("site", "/", &site, vec![backend(node, start_web().await)]));
    let ingress = Ingress::with_routes(node, routes).await;
    ingress.manager.put_certificate("own.wild.test");

    // The backend's own certificate reaches the client.
    let theirs = client(pki.ca.pem(), "http/1.1");
    for host in ["pass.test", "a.wild.test", "PASS.test"] {
        let mut tls = connect(&theirs, ingress.https, host).await.unwrap_or_else(|e| panic!("{host}: {e:#}"));
        let (head, body) = exchange(&mut tls, &format!("GET /x HTTP/1.1\r\nHost: {host}\r\n\r\n")).await;
        assert!(head.starts_with("http/1.1 200 "), "{head}");
        assert_eq!(body, format!("{host} /x "), "nothing was added to the request");
    }
    assert!(connect(&theirs, ingress.https, "closed.test").await.is_err());
    // Other hosts end here, also one that a passed on wildcard covers.
    assert_eq!(ingress.get("/x").await.0, StatusCode::OK);
    let ours = ingress.manager.client("h2");
    wait_for("certificate", LONG, async || connect(&ours, ingress.https, "own.wild.test").await.ok()).await;

    // A ClientHello that comes in pieces.
    let config = rustls::ClientConfig::clone(theirs.config());
    let mut hello = Vec::new();
    let name = "pass.test".try_into().unwrap();
    rustls::ClientConnection::new(Arc::new(config), name).unwrap().write_tls(&mut hello).unwrap();
    let mut tcp = TcpStream::connect(ingress.https).await.unwrap();
    for part in hello.chunks(hello.len() / 3) {
        tcp.write_all(part).await.unwrap();
        sleep(Duration::from_millis(50)).await;
    }
    const HANDSHAKE: u8 = 22;
    assert_eq!(timeout(LONG, tcp.read_u8()).await.unwrap().unwrap(), HANDSHAKE);
    // Something else than TLS gets an alert.
    const ALERT: u8 = 21;
    let mut tcp = TcpStream::connect(ingress.https).await.unwrap();
    tcp.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    assert_eq!(timeout(LONG, tcp.read_u8()).await.unwrap().unwrap(), ALERT);
}

#[tokio::test]
async fn serves_wildcards_with_their_certificate() {
    let node: IpAddr = "127.0.9.14".parse().unwrap();
    let web = vec![backend(node, start_web().await)];
    let options = v1::Ingress {
        hosts: vec![HOST_NAME.into(), "*.shop.test".into()],
        tls_secret: "cert".into(),
        ..Default::default()
    };
    let exact = v1::Ingress { host: "www.shop.test".into(), ..Default::default() };
    let routes = [route("wild", "/", &options, web.clone()), route("www", "/www", &exact, web)];
    let ingress = Ingress::with_routes(node, routes).await;
    ingress.manager.put_certificate("*.shop.test");
    let tls = ingress.manager.client("http/1.1");
    let get = async |sni: &str, host: &str, path: &str| {
        let mut tls = wait_for("certificate", LONG, async || connect(&tls, ingress.https, sni).await.ok()).await;
        exchange(&mut tls, &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n")).await
    };
    for (host, path, want) in [
        ("a.shop.test", "/", "http/1.1 200 "),
        ("b.shop.test", "/x", "http/1.1 200 "),
        // The exact host has its own routes, and the wildcard's certificate
        // while it has none.
        ("www.shop.test", "/www", "http/1.1 200 "),
        ("www.shop.test", "/", "http/1.1 404 "),
    ] {
        let (head, _) = get(host, host, path).await;
        assert!(head.starts_with(want), "{host}{path}: {head}");
    }
    // A wildcard stands for one label.
    assert!(get("a.shop.test", "a.b.shop.test", "/").await.0.starts_with("http/1.1 404 "));
    assert!(connect(&tls, ingress.https, "a.b.shop.test").await.is_err());
    assert!(connect(&tls, ingress.https, "shop.test").await.is_err());
}

#[tokio::test]
async fn changes_requests_and_answers() {
    let node: IpAddr = "127.0.9.15".parse().unwrap();
    let web = vec![backend(node, start_web().await)];
    let changes = |set: &[(&str, &str)], remove: &[&str]| v1::HeaderChanges {
        set: set.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        remove: remove.iter().map(|r| r.to_string()).collect(),
        ..Default::default()
    };
    let options = on_host(v1::Ingress {
        strip_prefix: true,
        no_https_redirect: true,
        request_headers: changes(&[("X-Hop", "set")], &["Cookie"]).into(),
        response_headers: changes(&[("Strict-Transport-Security", "max-age=1")], &["Server"]).into(),
        ..Default::default()
    });
    let slow = v1::IngressRoute { timeout_seconds: 1, ..route("site", "/api/slow", &options, web.clone()) };
    let plain = on_host(v1::Ingress::default());
    let routes = [route("site", "/api", &options, web.clone()), slow, route("plain", "/plain", &plain, web)];
    let ingress = Ingress::with_routes(node, routes).await;

    for (path, want) in [
        ("/api", "app.test / https"),
        ("/api/", "app.test / https"),
        ("/api/x/y?q=1", "app.test /x/y https"),
        ("/%61pi/%2Fx", "app.test /%2Fx https"),
        ("/plain/api", "app.test /plain/api https"),
    ] {
        assert_eq!(ingress.get(path).await, (StatusCode::OK, want.into()), "{path}");
    }
    let request = http::Request::get("https://app.test/api/headers").header(COOKIE, "a=1").header("x-hop", "theirs");
    let answer = ingress.request(request, "").await;
    assert!(answer.body().contains("\ncookie=\n") && answer.body().contains("\nx-hop=set\n"), "{}", answer.body());
    assert_eq!(answer.headers()["strict-transport-security"], "max-age=1");
    assert!(!answer.headers().contains_key("server"));
    // Each route has its own prefix and time.
    assert_eq!(ingress.get("/api/slow/slow").await.0, StatusCode::GATEWAY_TIMEOUT);

    // Plain HTTP is served only where the Ingress says so.
    let mut http = TcpStream::connect(ingress.http).await.unwrap();
    for (path, status, want) in [
        ("/api/x", 200, "app.test /x http"),
        ("/plain", 308, ""),
        ("/.well-known/acme-challenge/x", 404, "404 page not found\n"),
    ] {
        let (head, body) = exchange(&mut http, &format!("GET {path} HTTP/1.1\r\nHost: app.test\r\n\r\n")).await;
        assert!(head.starts_with(&format!("http/1.1 {status} ")), "{path}: {head}");
        assert_eq!(body, want, "{path}");
    }
}

#[tokio::test]
async fn limits_clients() {
    let node: IpAddr = "127.0.9.16".parse().unwrap();
    let web = vec![backend(node, start_web().await)];
    let allow = |cidr: &str| on_host(v1::Ingress { allow_cidrs: vec![cidr.into()], ..Default::default() });
    let body = on_host(v1::Ingress { max_body_bytes: 1000, ..Default::default() });
    let rate_limit = v1::RateLimit { requests: 2, seconds: 3600, ..Default::default() };
    let rate = on_host(v1::Ingress { rate_limit: rate_limit.into(), ..Default::default() });
    let ingress = Ingress::with_routes(
        node,
        [
            route("in", "/in", &allow("127.0.0.0/8"), web.clone()),
            route("out", "/out", &allow("192.0.2.0/24"), web.clone()),
            route("body", "/upload", &body, web.clone()),
            route("rate", "/rate", &rate, web.clone()),
            route("rate", "/rate/other", &rate, web.clone()),
        ],
    )
    .await;
    assert_eq!(ingress.get("/in").await.0, StatusCode::OK);
    assert_eq!(ingress.get("/out").await.0, StatusCode::FORBIDDEN);

    for (len, want) in [(1000, StatusCode::OK), (1001, StatusCode::PAYLOAD_TOO_LARGE)] {
        let request = || http::Request::post("https://app.test/upload");
        assert_eq!(ingress.send(request(), vec![1; len]).await.0, want, "{len} bytes");
        // In chunks nobody knows the length before.
        let mut client = ingress.connect("http/1.1").await.unwrap();
        let head = "POST /upload HTTP/1.1\r\nHost: app.test\r\nTransfer-Encoding: chunked\r\n\r\n";
        let rest = "x".repeat(len - 600);
        let chunks = format!("{head}258\r\n{}\r\n{:x}\r\n{rest}\r\n0\r\n\r\n", "x".repeat(600), len - 600);
        let (answer, _) = exchange(&mut client, &chunks).await;
        assert!(answer.starts_with(&format!("http/1.1 {} ", want.as_u16())), "{len} bytes: {answer}");
    }

    // One limit for the whole Ingress, which an unrelated change does not reset.
    assert_eq!(ingress.get("/rate").await.0, StatusCode::OK);
    assert_eq!(ingress.get("/rate/other").await.0, StatusCode::OK);
    ingress.manager.put_route(route("new", "/new", &on_host(v1::Ingress::default()), web));
    wait_for("new route", LONG, async || (ingress.get("/new").await.0 == StatusCode::OK).then_some(())).await;
    let answer = ingress.request(http::Request::get("https://app.test/rate"), "").await;
    assert_eq!(answer.status(), StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = answer.headers()[RETRY_AFTER].to_str().unwrap().parse().unwrap();
    assert!((1700..=1800).contains(&wait), "{wait}");
}

#[tokio::test]
async fn sticks_to_a_backend() {
    let node: IpAddr = "127.0.9.17".parse().unwrap();
    let mut backends = Vec::new();
    for i in 0..4 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        // The cookie wins over the backends of this cluster.
        backends.push(v1::IngressBackend { local: i < 2, ..backend(node, listener.local_addr().unwrap()) });
        let router = axum::Router::new().fallback(move || async move { i.to_string() });
        tokio::spawn(async move { axum::serve(listener, router).await });
    }
    let options = on_host(v1::Ingress { sticky: true, ..Default::default() });
    let sticky = |backends: &[v1::IngressBackend]| route("sticky", "/", &options, backends.to_vec());
    let ingress = Ingress::with_routes(node, [sticky(&backends)]).await;
    let get = async |cookie: &str| {
        let request = http::Request::get("https://app.test/").header(COOKIE, cookie);
        let answer = ingress.request(request, "").await;
        let cookie = answer.headers().get(SET_COOKIE).map(|c| c.to_str().unwrap().to_owned());
        (answer.into_body(), cookie)
    };
    let (first, cookie) = get("a=1").await;
    let cookie = cookie.expect("no cookie");
    let (pair, attributes) = cookie.split_once("; ").unwrap();
    assert_eq!(attributes, "Path=/; HttpOnly; Secure");
    for _ in 0..20 {
        assert_eq!(get(&format!("a=1; {pair}")).await, (first.clone(), None));
    }
    // Without its backend the client gets another one, and a cookie for it.
    let gone: usize = first.parse().unwrap();
    let left = [&backends[..gone], &backends[gone + 1..]].concat();
    ingress.manager.put_route(sticky(&left));
    let (second, new) =
        wait_for("another backend", LONG, async || Some(get(pair).await).filter(|a| a.1.is_some())).await;
    assert_ne!(second, first);
    let new = new.unwrap();
    assert_eq!(get(new.split_once(';').unwrap().0).await, (second, None));
    assert!(get("atellar-x=y; =; nonsense").await.1.is_some());
}

/// A changed Secret is served without a failed connection or request.
#[tokio::test]
async fn rotates_certificates_under_load() {
    let node: IpAddr = "127.0.9.18".parse().unwrap();
    let options = on_host(v1::Ingress { tls_secret: "cert".into(), ..Default::default() });
    let web = vec![backend(node, start_web().await)];
    let ingress = Arc::new(Ingress::with_routes(node, [route("site", "/", &options, web)]).await);
    let served = async || {
        let tls = ingress.connect("h2").await.unwrap();
        tls.get_ref().1.peer_certificates().unwrap()[0].clone()
    };
    let end = Instant::now() + Duration::from_secs(3);
    let mut clients = JoinSet::new();
    for _ in 0..8 {
        let ingress = ingress.clone();
        clients.spawn(async move {
            let mut requests = 0;
            while Instant::now() < end {
                assert_eq!(ingress.get("/x").await.0, StatusCode::OK);
                requests += 1;
            }
            requests
        });
    }
    let mut last = served().await;
    while Instant::now() < end {
        last = ingress.manager.put_certificate(HOST_NAME);
        wait_for("the new certificate", LONG, async || (served().await == last).then_some(())).await;
    }
    let requests: usize = clients.join_all().await.iter().sum();
    assert!(requests > 50, "{requests}");

    // A Secret that breaks or is gone leaves the last good certificate.
    let broken = v1::Certificate { host: HOST_NAME.into(), cert_pem: "x".into(), ..Default::default() };
    let certificate = key("certificates", HOST_NAME);
    ingress.manager.feed.put(&certificate, resource(broken));
    sleep(Duration::from_millis(300)).await;
    assert_eq!(served().await, last);
    ingress.manager.feed.delete(&certificate);
    sleep(Duration::from_millis(300)).await;
    assert_eq!(served().await, last);
}

/// Collects what is logged.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl io::Write for Log {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn counts_and_logs() {
    let log = Log::default();
    let writer = log.clone();
    // Everything in this test runs on this thread.
    let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(move || writer.clone()).finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let node: IpAddr = "127.0.9.19".parse().unwrap();
    let web = vec![backend(node, start_web().await)];
    let logged = on_host(v1::Ingress { access_log: true, no_https_redirect: true, ..Default::default() });
    let quiet = on_host(v1::Ingress::default());
    let echo = serve_tcp(|mut tcp| async move {
        let (mut read, mut write) = tcp.split();
        tokio::io::copy(&mut read, &mut write).await
    })
    .await;
    let port = free_addr().await.port();
    let routes = [
        route("logged", "/", &logged, web.clone()),
        route("quiet", "/quiet", &quiet, web),
        tcp_route(port, false, backend(node, echo)),
    ];
    let ingress = Ingress::with_routes(node, routes).await;
    ingress.get("/a?token=hidden").await;
    ingress.get("/quiet").await;
    let mut open = ingress.connect("http/1.1").await.unwrap();
    exchange(&mut open, "GET /b HTTP/1.1\r\nHost: app.test\r\n\r\n").await;
    // A client that does not wait for its answer.
    let mut gone = ingress.connect("http/1.1").await.unwrap();
    gone.write_all(b"GET /slow HTTP/1.1\r\nHost: app.test\r\n\r\n").await.unwrap();
    sleep(Duration::from_millis(200)).await;
    drop(gone);
    let mut tcp = wait_for("tcp listener", LONG, async || TcpStream::connect(("127.0.0.1", port)).await.ok()).await;
    tcp.write_all(b"x").await.unwrap();
    tcp.read_u8().await.unwrap();

    let want = [
        r#"atellar_ingress_requests_total{ingress="shop/logged",status="200"} 2"#,
        r#"atellar_ingress_requests_total{ingress="shop/logged",status="499"} 1"#,
        r#"atellar_ingress_requests_total{ingress="shop/quiet",status="200"} 1"#,
        r#"atellar_ingress_request_duration_seconds_count{ingress="shop/logged"} 3"#,
        r#"atellar_ingress_open_connections{ingress="shop/logged"} 1"#,
        r#"atellar_ingress_open_connections{ingress="shop/quiet"} 0"#,
        r#"atellar_ingress_open_connections{ingress="db/pg"} 1"#,
    ];
    let mut metrics = TcpStream::connect(ingress.metrics).await.unwrap();
    let mut last = String::new();
    let end = Instant::now() + LONG;
    while !want.iter().all(|line| last.lines().any(|l| l == *line)) {
        assert!(Instant::now() < end, "{last}");
        sleep(Duration::from_millis(50)).await;
        last = exchange(&mut metrics, "GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n").await.1;
    }
    // The public side does not have them.
    let mut http = TcpStream::connect(ingress.http).await.unwrap();
    for host in ["app.test", "other.test"] {
        let (_, body) = exchange(&mut http, &format!("GET /metrics HTTP/1.1\r\nHost: {host}\r\n\r\n")).await;
        assert!(!body.contains("atellar_ingress"), "{body}");
    }
    ingress.manager.feed.delete(&key("ingress_routes", "shop/quiet/quiet"));
    wait_for("the removed Ingress to go", LONG, async || {
        let (_, body) = exchange(&mut metrics, "GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n").await;
        (!body.contains("shop/quiet") && body.contains("shop/logged")).then_some(())
    })
    .await;

    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    let requests: Vec<_> = log.lines().filter(|l| l.contains("atellar_ingress::access")).collect();
    assert_eq!(requests.len(), 4, "{log}");
    let want =
        r#"request ingress="shop/logged" client=127.0.0.1 method=GET host="app.test" path="/a" status=200 bytes=17"#;
    assert!(requests[0].contains(want), "{}", requests[0]);
    assert!(!log.contains("hidden"));
}
