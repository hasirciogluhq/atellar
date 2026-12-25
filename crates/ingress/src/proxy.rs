//! Forwards requests to backends through origin tunnels.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context as TaskContext, Poll, ready};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use atellar_origin::{Dialer, Target};
use bytes::Bytes;
use http::header::{
    CONNECTION, CONTENT_LENGTH, COOKIE, HOST, HeaderName, PROXY_AUTHENTICATE, PROXY_AUTHORIZATION, RETRY_AFTER,
    SET_COOKIE, TE, TRANSFER_ENCODING, UPGRADE,
};
use http::uri::{Authority, PathAndQuery, Scheme};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri, Version};
use http_body_util::{Either, Empty};
use hyper::body::{Body as _, Frame, Incoming, SizeHint};
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper_util::rt::TokioIo;
use tokio::io::copy_bidirectional;
use tokio::time::timeout;

use crate::connections::{Client, Tasks};
use crate::http::{Body, status};
use crate::table::{Backend, Route};
use crate::upstream::{Connection, Pool, RequestBody, Slot, Upstream};

/// The time one backend gets to accept a connection before the next is tried.
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);

const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
const X_FORWARDED_HOST: HeaderName = HeaderName::from_static("x-forwarded-host");
const X_FORWARDED_PROTO: HeaderName = HeaderName::from_static("x-forwarded-proto");
const X_FORWARDED_PREFIX: HeaderName = HeaderName::from_static("x-forwarded-prefix");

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

/// The body of a client's request.
pub struct Upload {
    body: Incoming,
    /// How many more bytes may come.
    limit: Option<Limit>,
}

struct Limit {
    left: u64,
    exceeded: Arc<AtomicBool>,
}

impl hyper::body::Body for Upload {
    type Data = Bytes;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let Some(frame) = ready!(Pin::new(&mut self.body).poll_frame(cx)?) else { return Poll::Ready(None) };
        if let (Some(limit), Some(data)) = (&mut self.limit, frame.data_ref()) {
            let Some(left) = limit.left.checked_sub(data.len() as u64) else {
                limit.exceeded.store(true, Ordering::Relaxed);
                return Poll::Ready(Some(Err("the request body is too large".into())));
            };
            limit.left = left;
        }
        Poll::Ready(Some(Ok(frame)))
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// A backend's answer.
struct Answer {
    response: Response<Incoming>,
    backend: Backend,
    slot: Option<Slot>,
}

pub struct Proxy {
    dialer: Dialer,
    pool: Arc<Pool>,
    tasks: Tasks,
}

impl Proxy {
    pub fn new(dialer: Dialer, tasks: Tasks) -> Self {
        Self { dialer, pool: Arc::default(), tasks }
    }

    /// Closes connections that were not used for a while.
    pub fn sweep(&self) {
        self.pool.sweep();
    }

    /// Opens a tunnel to a backend.
    pub async fn dial(&self, backend: &Backend) -> Result<atellar_origin::Stream> {
        let Target { namespace_id, addr } = &backend.target;
        let dial = timeout(DIAL_TIMEOUT, self.dialer.dial(backend.node, &backend.target));
        let name = || format!("tunnel to {addr} in namespace {namespace_id} via {}", backend.node);
        dial.await.with_context(name)?.with_context(name)
    }

    /// Answers a request with the response of one of the route's backends, or
    /// refuses it when its Ingress does not let it in. The route's timeout
    /// covers everything until the response headers arrive.
    pub async fn forward(
        &self,
        route: &Route,
        mut request: Request<Incoming>,
        authority: &Authority,
        client: &Arc<Client>,
    ) -> Response<Body> {
        let options = &route.options;
        if !options.allows(client.ip) {
            return status(StatusCode::FORBIDDEN);
        }
        if let Some(Err(wait)) = options.limiter.as_ref().map(|l| l.take(client.ip)) {
            let mut response = status(StatusCode::TOO_MANY_REQUESTS);
            response.headers_mut().insert(RETRY_AFTER, (wait.as_secs() + 1).into());
            return response;
        }
        if options.max_body.is_some_and(|max| request.body().size_hint().lower() > max) {
            return status(StatusCode::PAYLOAD_TOO_LARGE);
        }
        // HTTP/2 backends cannot upgrade a connection, and nobody upgrades to
        // HTTP/2: its requests would pass the routes and their limits by.
        let http2 = route.upstream == Some(Upstream::H2c);
        let upgrade = upgrade_of(request.headers())
            .filter(|p| !http2 && !p.as_bytes().to_ascii_lowercase().starts_with(b"h2"))
            .cloned();
        let preferred = route.sticky.as_ref().and_then(|s| s.backend(cookie(request.headers(), &s.cookie)?));
        let too_large = Arc::default();
        let upgraded = upgrade.is_some().then(|| hyper::upgrade::on(&mut request));
        let result = match outgoing(route, request, upgrade.as_ref(), authority, client, &too_large) {
            Ok(request) => timeout(route.timeout, self.send(route, request, preferred)).await,
            Err(e) => Ok(Err(e)),
        };
        let result = match result {
            Ok(result) => result.and_then(|answer| self.answer(route, answer, preferred, upgrade, upgraded, client)),
            Err(_) => {
                tracing::debug!(route = options.name, "ingress: timeout");
                return status(StatusCode::GATEWAY_TIMEOUT);
            }
        };
        result.unwrap_or_else(|e| {
            tracing::debug!(route = options.name, "ingress: {e:#}");
            let too_large = too_large.load(Ordering::Relaxed);
            status(if too_large { StatusCode::PAYLOAD_TOO_LARGE } else { StatusCode::BAD_GATEWAY })
        })
    }

    /// Sends a request to the first backend that takes it. Once a backend may
    /// have seen the request it is only sent again when it may be repeated and
    /// the connection was used before, since the backend can close those at any
    /// time.
    async fn send(
        &self,
        route: &Route,
        mut request: Request<RequestBody>,
        preferred: Option<Backend>,
    ) -> Result<Answer> {
        let upstream = route.upstream.as_ref().context("no CA to verify the backends with")?;
        let mut error = anyhow!("no backend");
        for backend in route.candidates(preferred) {
            let key = (backend.node, backend.target, upstream.clone());
            loop {
                let idle = self.pool.take(&key);
                let reused = idle.is_some();
                let mut connection = match idle {
                    Some(connection) => connection,
                    None => match self.connect(&backend, upstream).await {
                        Ok(connection) => {
                            if let Connection::Http2(connection) = &connection {
                                self.pool.share(key.clone(), connection.clone());
                            }
                            connection
                        }
                        Err(e) => {
                            error = e;
                            break;
                        }
                    },
                };
                let copy = if reused { repeat(&request) } else { None };
                match connection.send(request).await {
                    Ok(response) => {
                        let slot = match connection {
                            Connection::Http2(connection) => Some(connection.into_slot()),
                            Connection::Http1(mut connection) => {
                                if response.status() != StatusCode::SWITCHING_PROTOCOLS {
                                    let pool = self.pool.clone();
                                    // Takes other requests once this response was read.
                                    self.tasks.spawn_background(async move {
                                        if connection.ready().await.is_ok() {
                                            pool.put(key, connection);
                                        }
                                    });
                                }
                                None
                            }
                        };
                        return Ok(Answer { response, backend, slot });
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

    async fn connect(&self, backend: &Backend, upstream: &Upstream) -> Result<Connection> {
        let tunnel = self.dial(backend).await?;
        let open = Connection::open(upstream, tunnel, &self.tasks);
        timeout(DIAL_TIMEOUT, open).await.context("connect to the backend")?.context("connect to the backend")
    }

    /// Turns a backend's response into the client's.
    fn answer(
        &self,
        route: &Route,
        Answer { mut response, backend, slot }: Answer,
        preferred: Option<Backend>,
        upgrade: Option<HeaderValue>,
        upgraded: Option<OnUpgrade>,
        client: &Arc<Client>,
    ) -> Result<Response<Body>> {
        *response.version_mut() = Version::HTTP_11;
        if response.status() != StatusCode::SWITCHING_PROTOCOLS {
            let headers = response.headers_mut();
            remove_hop_by_hop(headers);
            route.options.response_headers.apply(headers);
            if let Some(sticky) = &route.sticky
                && preferred != Some(backend)
                && let Some(id) = sticky.id(&backend)
            {
                let secure = if client.https { "; Secure" } else { "" };
                let cookie = format!("{}={id}; Path=/; HttpOnly{secure}", sticky.cookie);
                headers.append(SET_COOKIE, HeaderValue::try_from(cookie)?);
            }
            return Ok(response.map(|body| Body::from(body).with_slot(slot)));
        }
        let accepted = upgrade_of(response.headers()).cloned();
        let same = |a: &HeaderValue, b: &HeaderValue| a.as_bytes().eq_ignore_ascii_case(b.as_bytes());
        let (Some(asked), Some(accepted), Some(upgraded)) = (upgrade, accepted, upgraded) else {
            bail!("the backend switched protocols without being asked");
        };
        if !same(&asked, &accepted) {
            bail!("the backend switched to {accepted:?} instead of {asked:?}");
        }
        let (backend, client) = (hyper::upgrade::on(&mut response), client.clone());
        self.tasks.spawn(async move {
            if let Err(e) = tunnel(upgraded, backend).await {
                tracing::debug!(client = %client.ip, "ingress: upgraded connection: {e:#}");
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
    route: &Route,
    request: Request<Incoming>,
    upgrade: Option<&HeaderValue>,
    authority: &Authority,
    client: &Client,
    too_large: &Arc<AtomicBool>,
) -> Result<Request<RequestBody>> {
    let options = &route.options;
    let http2 = route.upstream == Some(Upstream::H2c);
    let (mut head, body) = request.into_parts();
    let mut target = head.uri.path_and_query().cloned().unwrap_or(PathAndQuery::from_static("/"));
    if options.strip_prefix {
        target = strip(route, &target)?;
    }
    if http2 {
        head.uri = Uri::builder().scheme(Scheme::HTTP).authority(authority.clone()).path_and_query(target).build()?;
        head.version = Version::HTTP_2;
    } else {
        head.uri = target.into();
        head.version = Version::HTTP_11;
    }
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
    let claims: Vec<HeaderName> = headers.keys().filter(|name| is_claim(name)).cloned().collect();
    for name in &claims {
        headers.remove(name);
    }
    let host = HeaderValue::from_str(authority.as_str())?;
    if http2 {
        headers.remove(HOST);
    } else {
        headers.insert(HOST, host.clone());
    }
    headers.insert(X_FORWARDED_HOST, host);
    headers.insert(X_FORWARDED_FOR, HeaderValue::try_from(client.ip.to_string())?);
    headers.insert(X_FORWARDED_PROTO, HeaderValue::from_static(if client.https { "https" } else { "http" }));
    if options.strip_prefix {
        headers.insert(X_FORWARDED_PREFIX, HeaderValue::from_str(route.path.trim_end_matches('/'))?);
    }
    options.request_headers.apply(headers);
    let body = if body.is_end_stream() {
        Either::Right(Empty::new())
    } else {
        if !http2 && !headers.contains_key(CONTENT_LENGTH) {
            // Without it hyper takes a GET for one without a body.
            headers.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
        }
        let limit = options.max_body.map(|left| Limit { left, exceeded: too_large.clone() });
        Either::Left(Upload { body, limit })
    };
    Ok(Request::from_parts(head, body))
}

/// Whether a header says where a request came from, which backends believe a
/// proxy. Many of them read `_` as `-`.
fn is_claim(name: &HeaderName) -> bool {
    let name = name.as_str().replace('_', "-");
    name == "forwarded" || name == "x-real-ip" || name.starts_with("x-forwarded-")
}

/// The request target without the path prefix of the route.
fn strip(route: &Route, target: &PathAndQuery) -> Result<PathAndQuery> {
    let path = route.strip(target.path()).context("the path of another route")?;
    let slash = if path.starts_with('/') { "" } else { "/" };
    let query = target.query().map(|q| format!("?{q}")).unwrap_or_default();
    Ok(PathAndQuery::try_from(format!("{slash}{path}{query}"))?)
}

/// The value of a cookie.
fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let cookies = headers.get_all(COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';'));
    cookies.filter_map(|c| c.trim().split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v)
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
