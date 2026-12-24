//! The HTTP and HTTPS listeners.

use std::io::Cursor;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use anyhow::{Result, bail, ensure};
use arc_swap::ArcSwap;
use bytes::Bytes;
use http::header::{CONTENT_TYPE, HOST, LOCATION, X_CONTENT_TYPE_OPTIONS};
use http::uri::Authority;
use http::{HeaderValue, Request, Response, StatusCode};
use http_body_util::{Either, Full};
use hyper::body::{Frame, Incoming, SizeHint};
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::server::{Acceptor, ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;

use crate::connections::{Active, Client, FIRST_REQUEST, Protocol, Tasks, serve_http};
use crate::metrics::Record;
use crate::proxy::Proxy;
use crate::table::{Route, Table};
use crate::tcp;
use crate::upstream::Slot;

/// The protocol ACME validators offer for TLS-ALPN-01.
const ACME_ALPN: &[u8] = b"acme-tls/1";
const CHALLENGE_PATH: &str = "/.well-known/acme-challenge/";
/// The most a client may send before its TLS ClientHello is complete.
const MAX_HELLO: usize = 64 << 10;

/// The body of a response: a backend's or one made here.
pub struct Body {
    data: Either<Incoming, Full<Bytes>>,
    record: Option<Record>,
    /// The request counts as active until its answer was sent.
    _active: Option<Active>,
    /// Its room on an HTTP/2 connection to the backend.
    _slot: Option<Slot>,
}

impl Body {
    pub fn with_guard(self, active: Active) -> Self {
        Self { _active: Some(active), ..self }
    }

    pub fn with_slot(self, slot: Option<Slot>) -> Self {
        Self { _slot: slot, ..self }
    }

    fn with_record(self, record: Record) -> Self {
        Self { record: Some(record), ..self }
    }
}

impl From<Incoming> for Body {
    fn from(body: Incoming) -> Self {
        Self { data: Either::Left(body), record: None, _active: None, _slot: None }
    }
}

impl From<String> for Body {
    fn from(text: String) -> Self {
        Self { data: Either::Right(text.into()), record: None, _active: None, _slot: None }
    }
}

impl hyper::body::Body for Body {
    type Data = Bytes;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let frame = Pin::new(&mut self.data).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &frame
            && let (Some(record), Some(data)) = (&mut self.record, frame.data_ref())
        {
            record.bytes += data.len() as u64;
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.data.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.data.size_hint()
    }
}

/// An answer without a body.
pub fn status(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(String::new().into());
    *response.status_mut() = status;
    response
}

fn text(status_code: StatusCode, text: String) -> Response<Body> {
    let mut response = status(status_code);
    *response.body_mut() = text.into();
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    response.headers_mut().insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    response
}

pub fn not_found() -> Response<Body> {
    text(StatusCode::NOT_FOUND, "404 page not found\n".into())
}

/// The host a request is for, with its port if it has one. `None` when it names
/// none or several.
fn authority<B>(request: &Request<B>) -> Option<Authority> {
    let authority = match request.uri().authority() {
        Some(authority) => authority.clone(),
        None => {
            let mut hosts = request.headers().get_all(HOST).iter();
            let (Some(host), None) = (hosts.next(), hosts.next()) else { return None };
            Authority::try_from(host.as_bytes()).ok()?
        }
    };
    (!authority.as_str().contains('@')).then_some(authority)
}

/// Answers plain HTTP: HTTP-01 challenges, and redirects to HTTPS for everything
/// else.
fn answer_plain<B>(table: &Table, request: &Request<B>) -> Response<Body> {
    if let Some(token) = request.uri().path().strip_prefix(CHALLENGE_PATH) {
        return match table.tokens.get(token) {
            Some(key_authorization) => text(StatusCode::OK, key_authorization.clone()),
            None => not_found(),
        };
    }
    let Some(authority) = authority(request) else { return status(StatusCode::BAD_REQUEST) };
    let path = request.uri().path_and_query().map_or("/", |p| p.as_str());
    let Ok(location) = HeaderValue::try_from(format!("https://{}{path}", authority.host())) else {
        return status(StatusCode::BAD_REQUEST);
    };
    let mut response = status(StatusCode::PERMANENT_REDIRECT);
    response.headers_mut().insert(LOCATION, location);
    response
}

/// Serves the connections of both listeners and proxies requests to the backends
/// of their route.
pub struct Server {
    tls: TlsAcceptor,
    table: Arc<ArcSwap<Table>>,
    proxy: Arc<Proxy>,
    tasks: Tasks,
}

impl Server {
    pub fn new(table: Arc<ArcSwap<Table>>, proxy: Arc<Proxy>, tasks: Tasks) -> Result<Self> {
        let mut config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Certificates(table.clone())));
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec(), ACME_ALPN.to_vec()];
        // Clients resume sessions without the server keeping them.
        config.ticketer = aws_lc_rs::Ticketer::new()?;
        Ok(Self { tls: Arc::new(config).into(), table, proxy, tasks })
    }

    /// Serves a connection to the HTTP listener.
    pub async fn serve_plain(self: Arc<Self>, tcp: TcpStream, client: SocketAddr) {
        let client = Arc::new(Client::new(client, false));
        serve_http(tcp, Protocol::Http1, &self.tasks, |request| {
            let (this, client) = (self.clone(), client.clone());
            async move {
                if !request.uri().path().starts_with(CHALLENGE_PATH)
                    && let Some(authority) = authority(&request)
                    && let Some(route) = this.route(&authority, &request).filter(|r| r.options.plain_http)
                {
                    return this.forward(&authority, &route, request, &client).await;
                }
                answer_plain(&this.table.load(), &request)
            }
        })
        .await;
    }

    /// Serves a connection to the HTTPS listener.
    pub async fn serve(self: Arc<Self>, tcp: TcpStream, client: SocketAddr) {
        let result = if self.table.load().passthrough.is_empty() {
            self.serve_tls(tcp, client).await
        } else {
            self.pass_or_serve_tls(tcp, client).await
        };
        if let Err(e) = result {
            tracing::debug!(%client, "ingress: TLS: {e:#}");
        }
    }

    /// Reads the ClientHello first: its server name decides whether the
    /// connection is passed on or served here.
    async fn pass_or_serve_tls(self: Arc<Self>, mut tcp: TcpStream, client: SocketAddr) -> Result<()> {
        let (hello, name) = timeout(FIRST_REQUEST, read_hello(&mut tcp)).await??;
        let route = name.and_then(|name| self.table.load().passthrough(&name).cloned());
        if let Some(route) = route {
            return tcp::forward(tcp, client, &route, &self.proxy, &hello).await;
        }
        let (read, write) = tcp.into_split();
        self.serve_tls(tokio::io::join(Cursor::new(hello).chain(read), write), client).await
    }

    async fn serve_tls(
        self: Arc<Self>,
        io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        client: SocketAddr,
    ) -> Result<()> {
        let tls = timeout(FIRST_REQUEST, self.tls.accept(io)).await??;
        let protocol = match tls.get_ref().1.alpn_protocol() {
            // The validator got what it needs with the handshake.
            Some(ACME_ALPN) => bail!("closed after an ACME validation"),
            Some(b"h2") => Protocol::Http2,
            _ => Protocol::Http1,
        };
        let client = Arc::new(Client::new(client, true));
        serve_http(tls, protocol, &self.tasks, |request| {
            let (this, client) = (self.clone(), client.clone());
            async move { this.answer(request, &client).await }
        })
        .await;
        Ok(())
    }

    async fn answer(&self, request: Request<Incoming>, client: &Arc<Client>) -> Response<Body> {
        let Some(authority) = authority(&request) else { return status(StatusCode::BAD_REQUEST) };
        match self.route(&authority, &request) {
            Some(route) => self.forward(&authority, &route, request, client).await,
            None => not_found(),
        }
    }

    fn route<B>(&self, authority: &Authority, request: &Request<B>) -> Option<Arc<Route>> {
        self.table.load().route(authority.host(), request.uri().path()).cloned()
    }

    async fn forward(
        &self,
        authority: &Authority,
        route: &Route,
        request: Request<Incoming>,
        client: &Arc<Client>,
    ) -> Response<Body> {
        client.serves(&route.options.stats);
        let mut record = Record::new(&route.options, &request, authority.host(), client.ip);
        let response = self.proxy.forward(route, request, authority, client).await;
        record.answered(response.status());
        response.map(|body| body.with_record(record))
    }
}

/// Reads until the TLS ClientHello is complete. Returns what was read and the
/// server name; none also for bytes that are not TLS.
async fn read_hello(tcp: &mut TcpStream) -> Result<(Vec<u8>, Option<String>)> {
    let (mut acceptor, mut hello) = (Acceptor::default(), Vec::new());
    while hello.len() < MAX_HELLO {
        let start = hello.len();
        ensure!(tcp.read_buf(&mut hello).await? > 0, "closed before the ClientHello");
        let mut new = &hello[start..];
        while !new.is_empty() {
            acceptor.read_tls(&mut new)?;
            match acceptor.accept() {
                Ok(None) => {}
                Ok(Some(accepted)) => {
                    let name = accepted.client_hello().server_name().map(Into::into);
                    return Ok((hello, name));
                }
                // The TLS server answers it with the right alert.
                Err(_) => return Ok((hello, None)),
            }
        }
    }
    bail!("the ClientHello is too long")
}

/// Picks certificates from the current table.
#[derive(Clone)]
struct Certificates(Arc<ArcSwap<Table>>);

impl std::fmt::Debug for Certificates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Certificates")
    }
}

impl ResolvesServerCert for Certificates {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let validator = hello.alpn().is_some_and(|mut protocols| protocols.any(|p| p == ACME_ALPN));
        self.0.load().certificate(hello.server_name()?, validator)
    }
}

#[cfg(test)]
mod tests {
    use atellar_api::{resource, v1};
    use http_body_util::BodyExt;

    use super::*;

    #[tokio::test]
    async fn answers_plain_http() {
        let challenge =
            v1::AcmeChallenge { token: "tok-1".into(), key_authorization: "tok-1.thumb".into(), ..Default::default() };
        let table = Table::new(&[Arc::new(resource(challenge))], &Table::default());
        let example = &["example.com"][..];
        for (desc, hosts, target, status, location, body) in [
            ("challenge", example, "/.well-known/acme-challenge/tok-1", 200, None, "tok-1.thumb"),
            ("challenge on any host", &["other.com"], "/.well-known/acme-challenge/tok-1", 200, None, "tok-1.thumb"),
            ("unknown token", example, "/.well-known/acme-challenge/nope", 404, None, "404 page not found\n"),
            ("redirect", example, "/a/b?q=1", 308, Some("https://example.com/a/b?q=1"), ""),
            ("redirect drops port", &["example.com:80"], "/", 308, Some("https://example.com/"), ""),
            ("redirect ipv6", &["[2001:db8::1]:80"], "/x", 308, Some("https://[2001:db8::1]/x"), ""),
            ("the target names the host", example, "http://real.com/x", 308, Some("https://real.com/x"), ""),
            ("no host", &[], "/", 400, None, ""),
            ("two hosts", &["example.com", "other.com"], "/", 400, None, ""),
            ("not a host", &["a b"], "/", 400, None, ""),
            ("user in the host", &["example.com@evil.com"], "/", 400, None, ""),
        ] {
            let mut request = Request::get(target);
            for host in hosts {
                request = request.header(HOST, *host);
            }
            let response = answer_plain(&table, &request.body(()).unwrap());
            assert_eq!(response.status(), status, "{desc}");
            assert_eq!(response.headers().get(LOCATION).map(|l| l.to_str().unwrap()), location, "{desc}");
            assert_eq!(response.into_body().collect().await.unwrap().to_bytes(), body, "{desc}");
        }
    }
}
