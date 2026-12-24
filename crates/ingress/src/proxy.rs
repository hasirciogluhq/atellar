//! Forwards requests to backends as HTTP/1.1 through origin tunnels.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use atellar_origin::{Dialer, Target};
use bytes::Bytes;
use http::header::{
    CONNECTION, CONTENT_LENGTH, COOKIE, FORWARDED, HOST, HeaderName, PROXY_AUTHENTICATE, PROXY_AUTHORIZATION, TE,
    TRANSFER_ENCODING, UPGRADE,
};
use http::uri::{Authority, PathAndQuery};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri, Version};
use http_body_util::{Either, Empty};
use hyper::body::{Body as _, Incoming};
use hyper::client::conn::http1::{self, SendRequest};
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper_util::rt::TokioIo;
use tokio::io::copy_bidirectional;
use tokio::time::{Instant, timeout};

use crate::connections::Tasks;
use crate::http::{Body, status};
use crate::table::{Backend, Route};

/// The time one backend gets to accept a connection before the next is tried.
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
/// Unused connections kept per backend, and for how long.
const MAX_IDLE: usize = 32;
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);

const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
const X_FORWARDED_HOST: HeaderName = HeaderName::from_static("x-forwarded-host");
const X_FORWARDED_PROTO: HeaderName = HeaderName::from_static("x-forwarded-proto");

/// Headers that are about one connection. `Trailer` stays: trailers are passed
/// on.
const HOP_BY_HOP: [HeaderName; 8] = [
    CONNECTION,
    HeaderName::from_static("keep-alive"),
    HeaderName::from_static("proxy-connection"),
    PROXY_AUTHENTICATE,
    PROXY_AUTHORIZATION,
    TE,
    TRANSFER_ENCODING,
    UPGRADE,
];

type RequestBody = Either<Incoming, Empty<Bytes>>;

pub struct Proxy {
    dialer: Dialer,
    idle: Arc<Pool>,
    tasks: Tasks,
}

impl Proxy {
    pub fn new(dialer: Dialer, tasks: Tasks) -> Self {
        Self { dialer, idle: Arc::default(), tasks }
    }

    /// Closes connections that were not used for a while.
    pub fn sweep(&self) {
        self.idle.sweep();
    }

    /// Opens a tunnel to a backend.
    pub async fn dial(&self, backend: &Backend) -> Result<atellar_origin::Stream> {
        let Target { namespace_id, addr } = &backend.target;
        let dial = timeout(DIAL_TIMEOUT, self.dialer.dial(backend.node, &backend.target));
        let name = || format!("tunnel to {addr} in namespace {namespace_id} via {}", backend.node);
        dial.await.with_context(name)?.with_context(name)
    }

    /// Answers a request with the response of one of the route's backends. The
    /// route's timeout covers everything until the response headers arrive.
    pub async fn forward(
        &self,
        route: &Route,
        mut request: Request<Incoming>,
        authority: &Authority,
        client: IpAddr,
    ) -> Response<Body> {
        let upgrade = upgrade_of(request.headers()).cloned();
        let upgraded = upgrade.is_some().then(|| hyper::upgrade::on(&mut request));
        let result = match outgoing(request, upgrade.as_ref(), authority, client) {
            Ok(request) => timeout(route.timeout, self.send(route, request)).await,
            Err(e) => Ok(Err(e)),
        };
        let result = match result {
            Ok(result) => result.and_then(|response| self.answer(response, upgrade, upgraded)),
            Err(_) => {
                tracing::debug!(route = route.name, "ingress: timeout");
                return status(StatusCode::GATEWAY_TIMEOUT);
            }
        };
        result.unwrap_or_else(|e| {
            tracing::debug!(route = route.name, "ingress: {e:#}");
            status(StatusCode::BAD_GATEWAY)
        })
    }

    /// Sends a request to the first backend that takes it. Once a backend may
    /// have seen the request it is only sent again when it may be repeated and
    /// the connection was used before, since the backend can close those at any
    /// time.
    async fn send(&self, route: &Route, mut request: Request<RequestBody>) -> Result<Response<Incoming>> {
        let mut error = anyhow!("no backend");
        for backend in route.candidates() {
            loop {
                let idle = self.idle.take(&backend);
                let reused = idle.is_some();
                let mut connection = match idle {
                    Some(connection) => connection,
                    None => match self.connect(&backend).await {
                        Ok(connection) => connection,
                        Err(e) => {
                            error = e;
                            break;
                        }
                    },
                };
                let copy = if reused { repeat(&request) } else { None };
                match connection.try_send_request(request).await {
                    Ok(response) => {
                        if response.status() != StatusCode::SWITCHING_PROTOCOLS {
                            self.keep(&backend, connection);
                        }
                        return Ok(response);
                    }
                    Err(mut e) => {
                        // An unsent request comes back.
                        let unsent = e.take_message();
                        error = e.into_error().into();
                        match unsent.or(copy) {
                            Some(unanswered) => request = unanswered,
                            None => return Err(error),
                        }
                        if !reused {
                            break;
                        }
                    }
                }
            }
        }
        Err(error)
    }

    async fn connect(&self, backend: &Backend) -> Result<SendRequest<RequestBody>> {
        let tunnel = TokioIo::new(self.dial(backend).await?);
        // Header names as HTTP/1 software writes them, for backends that compare case.
        let (sender, connection) = http1::Builder::new().title_case_headers(true).handshake(tunnel).await?;
        // Its errors reach the request.
        self.tasks.spawn_background(connection.with_upgrades());
        Ok(sender)
    }

    /// Keeps a connection for other requests once its response was read.
    fn keep(&self, backend: &Backend, mut connection: SendRequest<RequestBody>) {
        let (idle, backend) = (self.idle.clone(), *backend);
        self.tasks.spawn_background(async move {
            if connection.ready().await.is_ok() {
                idle.put(&backend, connection);
            }
        });
    }

    /// Turns a backend's response into the client's.
    fn answer(
        &self,
        mut response: Response<Incoming>,
        upgrade: Option<HeaderValue>,
        client: Option<OnUpgrade>,
    ) -> Result<Response<Body>> {
        *response.version_mut() = Version::HTTP_11;
        if response.status() != StatusCode::SWITCHING_PROTOCOLS {
            remove_hop_by_hop(response.headers_mut());
            return Ok(response.map(Body::from));
        }
        let accepted = upgrade_of(response.headers()).cloned();
        let same = |a: &HeaderValue, b: &HeaderValue| a.as_bytes().eq_ignore_ascii_case(b.as_bytes());
        let (Some(asked), Some(accepted), Some(client)) = (upgrade, accepted, client) else {
            bail!("the backend switched protocols without being asked");
        };
        if !same(&asked, &accepted) {
            bail!("the backend switched to {accepted:?} instead of {asked:?}");
        }
        let backend = hyper::upgrade::on(&mut response);
        self.tasks.spawn(async move {
            if let Err(e) = tunnel(client, backend).await {
                tracing::debug!("ingress: upgraded connection: {e:#}");
            }
        });
        remove_hop_by_hop(response.headers_mut());
        set_upgrade(response.headers_mut(), accepted);
        Ok(response.map(|_| String::new().into()))
    }
}

/// Moves bytes between two upgraded connections until both ended.
async fn tunnel(client: OnUpgrade, backend: OnUpgrade) -> Result<()> {
    let (client, backend): (Upgraded, Upgraded) = tokio::try_join!(client, backend)?;
    copy_bidirectional(&mut TokioIo::new(client), &mut TokioIo::new(backend)).await?;
    Ok(())
}

/// The request as the backend gets it.
fn outgoing(
    request: Request<Incoming>,
    upgrade: Option<&HeaderValue>,
    authority: &Authority,
    client: IpAddr,
) -> Result<Request<RequestBody>> {
    let (mut head, body) = request.into_parts();
    head.uri = Uri::from(head.uri.path_and_query().cloned().unwrap_or(PathAndQuery::from_static("/")));
    head.version = Version::HTTP_11;
    let headers = &mut head.headers;
    let trailers = tokens(headers, &TE).any(|t| t.eq_ignore_ascii_case("trailers"));
    remove_hop_by_hop(headers);
    if trailers {
        headers.insert(TE, HeaderValue::from_static("trailers"));
    }
    if let Some(upgrade) = upgrade {
        set_upgrade(headers, upgrade.clone());
    }
    // HTTP/2 clients may split cookies, HTTP/1 has one header for them.
    if headers.get_all(COOKIE).iter().nth(1).is_some() {
        let cookies: Vec<_> = headers.get_all(COOKIE).iter().map(HeaderValue::as_bytes).collect();
        let cookies = HeaderValue::from_bytes(&cookies.join(&b"; "[..]))?;
        headers.insert(COOKIE, cookies);
    }
    // Only the ingress knows who the client is; its own claims are dropped.
    headers.remove(FORWARDED);
    let host = HeaderValue::from_str(authority.as_str())?;
    headers.insert(HOST, host.clone());
    headers.insert(X_FORWARDED_HOST, host);
    headers.insert(X_FORWARDED_FOR, HeaderValue::try_from(client.to_string())?);
    headers.insert(X_FORWARDED_PROTO, HeaderValue::from_static("https"));
    let body = if body.is_end_stream() {
        Either::Right(Empty::new())
    } else {
        if !headers.contains_key(CONTENT_LENGTH) {
            // Without it hyper takes a GET for one without a body.
            headers.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
        }
        Either::Left(body)
    };
    Ok(Request::from_parts(head, body))
}

/// A copy of a request that has no body and may reach a backend twice.
fn repeat(request: &Request<RequestBody>) -> Option<Request<RequestBody>> {
    let safe = matches!(*request.method(), Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE);
    let key = |name| request.headers().contains_key(name);
    if !matches!(request.body(), Either::Right(_)) || !(safe || key("idempotency-key") || key("x-idempotency-key")) {
        return None;
    }
    let mut copy = Request::new(Either::Right(Empty::new()));
    copy.method_mut().clone_from(request.method());
    copy.uri_mut().clone_from(request.uri());
    copy.headers_mut().clone_from(request.headers());
    Some(copy)
}

/// The comma-separated values of a header.
fn tokens<'a>(headers: &'a HeaderMap, name: &HeaderName) -> impl Iterator<Item = &'a str> {
    headers.get_all(name).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).map(str::trim)
}

/// The protocol a message upgrades to.
fn upgrade_of(headers: &HeaderMap) -> Option<&HeaderValue> {
    let protocol = headers.get(UPGRADE)?;
    tokens(headers, &CONNECTION).any(|t| t.eq_ignore_ascii_case("upgrade")).then_some(protocol)
}

fn set_upgrade(headers: &mut HeaderMap, protocol: HeaderValue) {
    headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(UPGRADE, protocol);
}

/// Removes headers about the connection they came on, with those `Connection`
/// lists.
fn remove_hop_by_hop(headers: &mut HeaderMap) {
    let listed: Vec<HeaderName> = tokens(headers, &CONNECTION).filter_map(|t| t.parse().ok()).collect();
    for name in listed.iter().chain(&HOP_BY_HOP) {
        headers.remove(name);
    }
}

/// Unused connections to backends.
#[derive(Default)]
struct Pool(Mutex<HashMap<(IpAddr, Target), Vec<Idle>>>);

struct Idle {
    connection: SendRequest<RequestBody>,
    since: Instant,
}

impl Idle {
    fn usable(&self) -> bool {
        !self.connection.is_closed() && self.since.elapsed() < IDLE_TIMEOUT
    }
}

impl Pool {
    /// Takes the connection used last.
    fn take(&self, backend: &Backend) -> Option<SendRequest<RequestBody>> {
        let mut pool = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let idle = pool.get_mut(&(backend.node, backend.target))?;
        while let Some(i) = idle.pop() {
            if i.usable() {
                return Some(i.connection);
            }
        }
        None
    }

    fn put(&self, backend: &Backend, connection: SendRequest<RequestBody>) {
        let mut pool = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let idle = pool.entry((backend.node, backend.target)).or_default();
        if idle.len() < MAX_IDLE {
            idle.push(Idle { connection, since: Instant::now() });
        }
    }

    fn sweep(&self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).retain(|_, idle| {
            idle.retain(Idle::usable);
            !idle.is_empty()
        });
    }
}
