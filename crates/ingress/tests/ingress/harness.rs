//! Everything around an ingress: a Manager, nodes with origin servers, and
//! clients.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use atellar_api::{resource, v1};
use atellar_auth::Credential;
use atellar_origin::{PORT, Route, Server};
use atellar_pki::testing::Pki;
use atellar_pki::{Identity, Kind, parse_csr};
use atellar_stream::{Feed, Workload, key};
use connectrpc::{
    ConnectError, ConnectRpcService, Encodable, InboundStream, RequestContext, Response, ServiceRequest, ServiceResult,
    ServiceStream,
};
use futures::{StreamExt, stream};
use rustls::RootCertStore;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_util::sync::CancellationToken;
use v1::__buffa::oneof::{workload_message, workload_update};

/// Serves its feed, signs tunnel certificates, grants every lease, and puts
/// challenges and certificates straight back into the feed.
#[derive(Clone, Default)]
pub struct Manager {
    pub feed: Feed,
    pub pki: Arc<Pki>,
    /// Tokens of the challenges published and removed.
    pub published: Arc<Mutex<Vec<String>>>,
    pub removed: Arc<Mutex<Vec<String>>>,
}

impl Manager {
    /// Serves on a free port of `127.0.0.1` for the rest of the test.
    pub async fn start(&self) -> Workload {
        let key_pair = self.pki.key_pair(&Identity::new(Kind::Manager, "eu", "manager"));
        let service = ConnectRpcService::new(v1::ManagerServiceServer::new(self.clone()));
        let router = axum::Router::new().fallback_service(service);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let manager = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move { atellar_pki::serve(listener, router, &key_pair, CancellationToken::new()).await });
        let ca_pem = self.pki.ca.pem().to_owned();
        Workload { manager, token: Credential::new("t"), ca_pem, node: "n1".into(), backbone_ip: String::new() }
    }

    /// Runs the agent side of the tunnel on `node`, where every backend is
    /// reachable through the host.
    pub async fn start_node(&self, node: IpAddr) {
        let key_pair = self.pki.key_pair(&Identity::new(Kind::Node, "eu", "n1").with_sans([node.to_string()]));
        let server = Server::new(&key_pair, self.pki.ca.pem(), |_| Some(Route::Host)).unwrap();
        let listener = TcpListener::bind((node, PORT)).await.unwrap();
        tokio::spawn(async move { server.serve(listener).await });
    }

    pub fn put_route(&self, route: v1::IngressRoute) {
        let id = format!("{}{}", route.name, route.path);
        self.feed.put(&key("ingress_routes", &id), resource(route));
    }

    /// Gives `host` a new certificate that [`Manager::client`] trusts, and
    /// returns it.
    pub fn put_certificate(&self, host: &str) -> CertificateDer<'static> {
        let issued = self.pki.issue(&Identity::new(Kind::Manager, "eu", "x").with_sans([host]));
        let (cert_pem, key_pem) = (issued.cert_pem, issued.key_pem);
        let der = CertificateDer::from_pem_slice(cert_pem.as_bytes()).unwrap();
        let certificate = v1::Certificate { host: host.into(), cert_pem, key_pem, ..Default::default() };
        self.feed.put(&key("certificates", host), resource(certificate));
        der
    }

    pub fn client(&self, alpn: &str) -> TlsConnector {
        client(self.pki.ca.pem(), alpn)
    }
}

/// A client that trusts one CA.
pub fn client(ca_pem: &str, alpn: &str) -> TlsConnector {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(ca_pem.as_bytes()).unwrap()).unwrap();
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![alpn.into()];
    Arc::new(config).into()
}

pub async fn connect(tls: &TlsConnector, https: SocketAddr, host: &str) -> anyhow::Result<TlsStream<TcpStream>> {
    let tcp = TcpStream::connect(https).await?;
    tcp.set_nodelay(true)?;
    Ok(tls.connect(ServerName::try_from(host.to_owned())?, tcp).await?)
}

impl v1::ManagerService for Manager {
    async fn register_node<'a>(
        &'a self,
        _: RequestContext,
        _: ServiceRequest<'_, v1::RegisterNodeRequest>,
    ) -> ServiceResult<impl Encodable<v1::RegisterNodeResponse> + Send + use<'a>> {
        Err::<Response<v1::RegisterNodeResponse>, _>(ConnectError::unimplemented(""))
    }

    async fn renew_node<'a>(
        &'a self,
        _: RequestContext,
        _: ServiceRequest<'_, v1::RenewNodeRequest>,
    ) -> ServiceResult<impl Encodable<v1::RenewNodeResponse> + Send + use<'a>> {
        Err::<Response<v1::RenewNodeResponse>, _>(ConnectError::unimplemented(""))
    }

    async fn sync(
        &self,
        _: RequestContext,
        _: InboundStream<v1::AgentMessage>,
    ) -> ServiceResult<ServiceStream<impl Encodable<v1::AgentUpdate> + Send + use<>>> {
        Err::<Response<ServiceStream<v1::AgentUpdate>>, _>(ConnectError::unimplemented(""))
    }

    async fn subscribe(
        &self,
        _: RequestContext,
        mut requests: InboundStream<v1::WorkloadMessage>,
    ) -> ServiceResult<ServiceStream<impl Encodable<v1::WorkloadUpdate> + Send + use<>>> {
        requests.next().await.unwrap()?;
        let changes = self.feed.serve().map(|changes| Ok(update(changes)));
        let this = self.clone();
        let answers = requests.filter_map(move |msg| {
            let answer = msg.map(|msg| this.answer(msg.to_owned_message().msg.unwrap())).transpose();
            async { answer }
        });
        Response::ok(stream::select(changes, answers).boxed())
    }
}

impl Manager {
    fn answer(&self, msg: workload_message::Msg) -> Option<v1::WorkloadUpdate> {
        use workload_message::Msg;
        match msg {
            Msg::CsrPem(csr) => {
                let id = Identity::new(Kind::Workload, "eu", "ingress");
                let cert = self.pki.ca.sign(&parse_csr(&csr).unwrap(), &id, SystemTime::now()).unwrap();
                return Some(update(workload_update::Msg::CertPem(cert)));
            }
            Msg::AcquireLease(host) => return Some(update(workload_update::Msg::Lease(host))),
            Msg::AcmeChallenge(challenge) => {
                self.published.lock().unwrap().push(challenge.token.clone());
                self.feed.put(&key("acme_challenges", &challenge.token.clone()), resource(*challenge));
            }
            Msg::DeleteAcmeChallenge(token) => {
                self.feed.delete(&key("acme_challenges", &token));
                self.removed.lock().unwrap().push(token);
            }
            Msg::Certificate(certificate) => {
                self.feed.put(&key("certificates", &certificate.host.clone()), resource(*certificate));
            }
            Msg::Subscribe(_) => panic!("subscribed twice"),
        }
        None
    }
}

fn update(msg: impl Into<workload_update::Msg>) -> v1::WorkloadUpdate {
    v1::WorkloadUpdate { msg: Some(msg.into()), ..Default::default() }
}

pub fn backend(node: IpAddr, addr: SocketAddr) -> v1::IngressBackend {
    v1::IngressBackend {
        node_backbone_ip: node.to_string(),
        namespace_id: 1,
        ip: addr.ip().to_string(),
        port: addr.port().into(),
        ..Default::default()
    }
}

/// An address for the ingress to listen on. Its port is below those that the
/// kernel hands out: other tests run meanwhile and would get it before.
pub async fn free_addr() -> SocketAddr {
    static NEXT: AtomicU16 = AtomicU16::new(20_000);
    loop {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, NEXT.fetch_add(1, Ordering::Relaxed)));
        if TcpListener::bind(addr).await.is_ok() {
            return addr;
        }
    }
}

/// Repeats `check` until it returns something.
pub async fn wait_for<T>(what: &str, limit: Duration, mut check: impl AsyncFnMut() -> Option<T>) -> T {
    let found = async {
        loop {
            if let Some(found) = check().await {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(limit, found).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}
