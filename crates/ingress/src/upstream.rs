//! Connections to backends: how they are made and kept.

use std::collections::HashMap;
use std::future::poll_fn;
use std::hash::{Hash, Hasher};
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Result;
use atellar_origin::{Stream, Target};
use bytes::Bytes;
use http::{Request, Response};
use http_body_util::{Either, Empty};
use hyper::body::Incoming;
use hyper::client::conn::{TrySendError, http1, http2};
use hyper_util::rt::TokioIo;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::Instant;
use tokio_rustls::TlsConnector;

use crate::connections::Tasks;
use crate::proxy::Upload;

/// Unused connections kept per backend, and for how long.
const MAX_IDLE: usize = 32;
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);

pub type RequestBody = Either<Upload, Empty<Bytes>>;

/// How the ingress talks to a backend.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Upstream {
    Http1,
    H2c,
    /// HTTP/1.1 over TLS, with the name the certificate must be for.
    Https(Arc<Tls>, String),
}

/// TLS to backends whose certificates come from one CA.
pub struct Tls {
    /// `None` accepts any certificate.
    ca_pem: Option<String>,
    connector: TlsConnector,
}

impl Tls {
    pub fn new(ca_pem: Option<&str>) -> Result<Self> {
        let mut config = match ca_pem {
            Some(ca_pem) => atellar_pki::client_config(ca_pem, None)?,
            None => ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                .with_safe_default_protocol_versions()?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AnyCertificate))
                .with_no_client_auth(),
        };
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self { ca_pem: ca_pem.map(Into::into), connector: Arc::new(config).into() })
    }

    pub fn trusts(&self, ca_pem: Option<&str>) -> bool {
        self.ca_pem.as_deref() == ca_pem
    }
}

impl std::fmt::Debug for Tls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tls").field("ca_pem", &self.ca_pem).finish_non_exhaustive()
    }
}

impl PartialEq for Tls {
    fn eq(&self, other: &Self) -> bool {
        self.ca_pem == other.ca_pem
    }
}

impl Eq for Tls {}

impl Hash for Tls {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.ca_pem.hash(state);
    }
}

/// Checks only that the server has the key of its certificate.
#[derive(Debug)]
struct AnyCertificate;

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &aws_lc_rs::default_provider().signature_verification_algorithms;
        rustls::crypto::verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &aws_lc_rs::default_provider().signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        aws_lc_rs::default_provider().signature_verification_algorithms.supported_schemes()
    }
}

/// A connection that takes a request.
pub enum Connection {
    Http1(http1::SendRequest<RequestBody>),
    Http2(Http2),
}

/// A connection for many requests at a time.
#[derive(Clone)]
pub struct Http2 {
    sender: http2::SendRequest<RequestBody>,
    /// Cloned for every request until its answer was read.
    stream: Arc<()>,
    /// How many requests at a time the backend takes.
    max_streams: Arc<AtomicUsize>,
}

impl Http2 {
    /// The requests on it, seen from the pool, which holds one clone itself.
    fn streams(&self) -> usize {
        Arc::strong_count(&self.stream) - 1
    }

    fn has_room(&self) -> bool {
        self.streams() < self.max_streams.load(Ordering::Relaxed)
    }

    /// What the answer to a request holds on to until it was read.
    pub fn into_slot(self) -> Slot {
        Slot(self.stream)
    }
}

/// Runs the tasks of HTTP/2 connections to backends.
#[derive(Clone)]
struct Background(Tasks);

impl<F: Future<Output: Send> + Send + 'static> hyper::rt::Executor<F> for Background {
    fn execute(&self, task: F) {
        self.0.spawn_background(task);
    }
}

/// The room of one request on an HTTP/2 connection, taken while this exists.
pub struct Slot(#[expect(dead_code, reason = "counted by its Arc")] Arc<()>);

impl Connection {
    /// Speaks `upstream` over a tunnel to a backend.
    pub async fn open(upstream: &Upstream, tunnel: Stream, tasks: &Tasks) -> Result<Self> {
        match upstream {
            Upstream::Http1 => Self::http1(tunnel, tasks).await,
            Upstream::H2c => {
                let (sender, mut connection) =
                    http2::Builder::new(Background(tasks.clone())).handshake(TokioIo::new(tunnel)).await?;
                let max_streams = Arc::new(AtomicUsize::new(connection.current_max_send_streams()));
                let max = max_streams.clone();
                tasks.spawn_background(poll_fn(move |cx| {
                    let ended = Pin::new(&mut connection).poll(cx);
                    max.store(connection.current_max_send_streams(), Ordering::Relaxed);
                    ended
                }));
                Ok(Self::Http2(Http2 { sender, stream: Arc::default(), max_streams }))
            }
            Upstream::Https(tls, name) => {
                let name = ServerName::try_from(name.clone())?;
                Self::http1(tls.connector.connect(name, tunnel).await?, tasks).await
            }
        }
    }

    async fn http1(io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static, tasks: &Tasks) -> Result<Self> {
        // Header names as HTTP/1 software writes them, for backends that compare case.
        let (sender, connection) = http1::Builder::new().title_case_headers(true).handshake(TokioIo::new(io)).await?;
        // Its errors reach the request.
        tasks.spawn_background(connection.with_upgrades());
        Ok(Self::Http1(sender))
    }

    #[expect(clippy::result_large_err, reason = "an unsent request comes back")]
    pub async fn send(
        &mut self,
        request: Request<RequestBody>,
    ) -> Result<Response<Incoming>, TrySendError<Request<RequestBody>>> {
        match self {
            Self::Http1(sender) => sender.try_send_request(request).await,
            Self::Http2(connection) => connection.sender.try_send_request(request).await,
        }
    }
}

type Key = (IpAddr, Target, Upstream);

/// Open connections to backends that have room for a request.
#[derive(Default)]
pub struct Pool {
    /// Connections without a request.
    http1: Mutex<HashMap<Key, Vec<Idle>>>,
    http2: Mutex<HashMap<Key, Vec<Shared>>>,
}

struct Idle {
    connection: http1::SendRequest<RequestBody>,
    since: Instant,
}

impl Idle {
    fn usable(&self) -> bool {
        !self.connection.is_closed() && self.since.elapsed() < IDLE_TIMEOUT
    }
}

struct Shared {
    connection: Http2,
    /// When its last request started.
    since: Instant,
}

impl Shared {
    fn usable(&self) -> bool {
        !self.connection.sender.is_closed() && (self.connection.streams() > 0 || self.since.elapsed() < IDLE_TIMEOUT)
    }
}

impl Pool {
    /// Takes the HTTP/1 connection used last, or shares an HTTP/2 connection.
    pub fn take(&self, key: &Key) -> Option<Connection> {
        if key.2 == Upstream::H2c {
            let mut pool = self.http2.lock().unwrap_or_else(PoisonError::into_inner);
            let connections = pool.get_mut(key)?;
            connections.retain(Shared::usable);
            let shared = connections.iter_mut().find(|s| s.connection.has_room())?;
            shared.since = Instant::now();
            return Some(Connection::Http2(shared.connection.clone()));
        }
        let mut pool = self.http1.lock().unwrap_or_else(PoisonError::into_inner);
        let idle = pool.get_mut(key)?;
        while let Some(i) = idle.pop() {
            if i.usable() {
                return Some(Connection::Http1(i.connection));
            }
        }
        None
    }

    /// Keeps an HTTP/1 connection for the next request.
    pub fn put(&self, key: Key, connection: http1::SendRequest<RequestBody>) {
        let mut pool = self.http1.lock().unwrap_or_else(PoisonError::into_inner);
        let idle = pool.entry(key).or_default();
        if idle.len() < MAX_IDLE {
            idle.push(Idle { connection, since: Instant::now() });
        }
    }

    /// Offers a new HTTP/2 connection to other requests.
    pub fn share(&self, key: Key, connection: Http2) {
        let mut pool = self.http2.lock().unwrap_or_else(PoisonError::into_inner);
        let connections = pool.entry(key).or_default();
        if connections.len() < MAX_IDLE {
            connections.push(Shared { connection, since: Instant::now() });
        }
    }

    pub fn sweep(&self) {
        self.http1.lock().unwrap_or_else(PoisonError::into_inner).retain(|_, idle| {
            idle.retain(Idle::usable);
            !idle.is_empty()
        });
        self.http2.lock().unwrap_or_else(PoisonError::into_inner).retain(|_, connections| {
            connections.retain(Shared::usable);
            !connections.is_empty()
        });
    }
}
