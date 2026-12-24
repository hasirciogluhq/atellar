use std::env;

use anyhow::ensure;
use atellar_api::v1;
use atellar_auth::{Bearer, Credential};
use tokio::sync::{Mutex, mpsc};

use crate::follow;

/// A system workload's (DNS, ingress) link to its Manager, set up from the
/// environment the Manager gives its containers.
#[derive(Clone, Debug)]
pub struct Workload {
    /// `host:port`.
    pub manager: String,
    pub token: Credential,
    pub ca_pem: String,
    pub node: String,
    pub backbone_ip: String,
}

/// What happens on a workload's stream.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// A new stream starts with a new snapshot: reset the
    /// [`Mirror`](crate::Mirror), which keeps what it has until the snapshot
    /// completes.
    Connected,
    Update(v1::WorkloadUpdate),
}

impl Workload {
    /// Reads `ATELLAR_MANAGER`, `ATELLAR_TOKEN`, `ATELLAR_CA`, `ATELLAR_NODE`
    /// and `ATELLAR_BACKBONE_IP`.
    pub fn from_env() -> anyhow::Result<Self> {
        let var = |name| env::var(name).unwrap_or_default();
        let [manager, token, ca_pem, node] =
            ["ATELLAR_MANAGER", "ATELLAR_TOKEN", "ATELLAR_CA", "ATELLAR_NODE"].map(var);
        ensure!(
            [&manager, &token, &ca_pem, &node].iter().all(|v| !v.is_empty()),
            "ATELLAR_MANAGER, ATELLAR_TOKEN, ATELLAR_CA and ATELLAR_NODE must be set; \
             system workloads run as Atellar DaemonSets"
        );
        let token = Credential::new(token);
        Ok(Self { manager, token, ca_pem, node, backbone_ip: var("ATELLAR_BACKBONE_IP") })
    }

    /// Keeps the workload's stream open until dropped and passes what happens
    /// on it to `handle`. `out` carries messages to the Manager, such as
    /// certificate requests; they wait while the stream is down.
    pub async fn subscribe(
        &self,
        kinds: &[&str],
        out: mpsc::Receiver<v1::WorkloadMessage>,
        handle: impl FnMut(Event),
    ) -> anyhow::Result<()> {
        let (transport, config) = atellar_pki::connect(&self.ca_pem, &self.manager, None)?;
        let client = v1::ManagerServiceClient::new(Bearer::new(transport, self.token.clone()), config);
        let subscribe = v1::Subscribe {
            kinds: kinds.iter().map(|k| k.to_string()).collect(),
            node: self.node.clone(),
            ..Default::default()
        };
        // Never contended: one stream follows the other.
        let ends = Mutex::new((out, handle));
        follow(vec![self.manager.clone()], |_| async {
            let (out, handle) = &mut *ends.lock().await;
            let (mut send, mut recv) = client.subscribe().await?.into_split();
            send.send(v1::WorkloadMessage { msg: Some(subscribe.clone().into()), ..Default::default() }).await?;
            handle(Event::Connected);
            let write = async {
                while let Some(msg) = out.recv().await {
                    if send.send(msg).await.is_err() {
                        break;
                    }
                }
                // The reader learns why the stream broke.
                std::future::pending::<()>().await
            };
            let read = async {
                while let Some(update) = recv.message().await? {
                    handle(Event::Update(update.to_owned_message()));
                }
                Ok(())
            };
            tokio::select! {
                result = read => result,
                () = write => unreachable!("the writer never ends"),
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, SystemTime};

    use atellar_api::resource;
    use atellar_auth::{self as auth, Authenticator, Interceptor, Principal};
    use atellar_pki::testing::Pki;
    use atellar_pki::{Identity, KeyPair, Kind};
    use connectrpc::{
        ConnectError, ConnectRpcService, Encodable, ErrorCode, InboundStream, RequestContext, Response, ServiceRequest,
        ServiceResult, ServiceStream,
    };
    use futures::{StreamExt, stream};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;
    use tokio_util::task::AbortOnDropHandle;
    use v1::__buffa::oneof::{workload_message, workload_update};

    use super::*;
    use crate::{Feed, Mirror, leader, not_leader};

    /// Serves its feed and answers every CSR with the caller's name. The first
    /// stream ends after the snapshot.
    #[derive(Default)]
    struct Manager {
        feed: Feed,
        streams: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Authenticator for Manager {
        async fn authenticate(&self, credential: &str) -> Result<Principal, auth::Error> {
            let claims = auth::verify(b"key", credential, SystemTime::now())?;
            Ok(Principal {
                ty: v1::SubjectType::Workload,
                scopes: auth::workload_scopes(&claims.name),
                name: claims.name,
                cluster: claims.cluster,
                key_hash: None,
                expires: None,
            })
        }
    }

    impl v1::ManagerService for Manager {
        async fn register_node<'a>(
            &'a self,
            _: RequestContext,
            _: ServiceRequest<'_, v1::RegisterNodeRequest>,
        ) -> ServiceResult<impl Encodable<v1::RegisterNodeResponse> + Send + use<'a>> {
            Err::<Response<v1::RegisterNodeResponse>, _>(not_leader("m:2"))
        }

        async fn renew_node<'a>(
            &'a self,
            _: RequestContext,
            _: ServiceRequest<'_, v1::RenewNodeRequest>,
        ) -> ServiceResult<impl Encodable<v1::RenewNodeResponse> + Send + use<'a>> {
            Response::ok(v1::RenewNodeResponse::default())
        }

        async fn sync(
            &self,
            _: RequestContext,
            _: InboundStream<v1::AgentMessage>,
        ) -> ServiceResult<ServiceStream<impl Encodable<v1::AgentUpdate> + Send + use<>>> {
            Err::<Response<ServiceStream<v1::AgentUpdate>>, _>(not_leader("m:2"))
        }

        async fn subscribe(
            &self,
            ctx: RequestContext,
            mut requests: InboundStream<v1::WorkloadMessage>,
        ) -> ServiceResult<ServiceStream<impl Encodable<v1::WorkloadUpdate> + Send + use<>>> {
            let caller = auth::principal(&ctx).unwrap().clone();
            assert!(auth::allows(caller.scopes.unwrap(), auth::Action::WorkloadDns));
            let first = requests.next().await.unwrap()?.to_owned_message();
            let Some(workload_message::Msg::Subscribe(sub)) = first.msg else { panic!("{first:?}") };
            assert_eq!((sub.kinds.as_slice(), sub.node.as_str()), (&["configs".to_string()][..], "n1"));
            let changes = self.feed.serve().map(|c| Ok(update(c)));
            let answers = requests.map(move |msg| match msg?.to_owned_message().msg {
                Some(workload_message::Msg::CsrPem(csr)) => {
                    Ok(update(workload_update::Msg::CertPem(format!("{csr} for {}", caller.name))))
                }
                msg => Err(ConnectError::invalid_argument(format!("{msg:?}"))),
            });
            let first = self.streams.fetch_add(1, Ordering::Relaxed) == 0;
            Response::ok(if first { changes.take(1).boxed() } else { stream::select(changes, answers).boxed() })
        }
    }

    fn update(msg: impl Into<workload_update::Msg>) -> v1::WorkloadUpdate {
        v1::WorkloadUpdate { msg: Some(msg.into()), ..Default::default() }
    }

    struct Server {
        manager: Arc<Manager>,
        workload: Workload,
        shutdown: CancellationToken,
        task: AbortOnDropHandle<anyhow::Result<()>>,
    }

    async fn serve() -> Server {
        let pki = Pki::default();
        let key_pair: KeyPair = pki.key_pair(&Identity::new(Kind::Manager, "eu", "manager"));
        let manager = Arc::new(Manager::default());
        let service = ConnectRpcService::new(v1::ManagerServiceServer::from_arc(manager.clone()))
            .with_limits(atellar_pki::limits())
            .with_interceptor(Interceptor::new(manager.clone(), &["/atellar.v1.ManagerService/RegisterNode"]));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let workload = Workload {
            manager: listener.local_addr().unwrap().to_string(),
            token: Credential::new(auth::workload_token(b"key", "dns", "eu", SystemTime::now())),
            ca_pem: pki.ca.pem().to_owned(),
            node: "n1".into(),
            backbone_ip: String::new(),
        };
        let (router, shutdown) = (axum::Router::new().fallback_service(service), CancellationToken::new());
        let stop = shutdown.clone();
        let task = tokio::spawn(async move { atellar_pki::serve(listener, router, &key_pair, stop).await });
        Server { manager, workload, shutdown, task: AbortOnDropHandle::new(task) }
    }

    fn config(value: &str) -> v1::Resource {
        resource(v1::Config { data: [("v".to_owned(), value.to_owned())].into_iter().collect(), ..Default::default() })
    }

    #[tokio::test]
    async fn follows_the_manager() {
        let server = serve().await;
        server.manager.feed.put("configs//a", config("1"));
        let valid = server.workload.token.get();
        server.workload.token.set("expired");

        let (out, messages) = mpsc::channel(1);
        let (events, mut seen) = mpsc::unbounded_channel();
        let workload = server.workload.clone();
        let _task = AbortOnDropHandle::new(tokio::spawn(async move {
            workload.subscribe(&["configs"], messages, |e| events.send(e).unwrap()).await
        }));
        let mut next = async || tokio::time::timeout(Duration::from_secs(10), seen.recv()).await.unwrap().unwrap();
        let mut mirror = Mirror::default();
        let changes = |mirror: &mut Mirror, event| {
            let Event::Update(v1::WorkloadUpdate { msg: Some(workload_update::Msg::Changes(c)), .. }) = event else {
                panic!("{event:?}")
            };
            mirror.apply(*c)
        };

        // The first stream is refused; the token renewed meanwhile works.
        assert_eq!(next().await, Event::Connected);
        server.workload.token.set(valid);
        assert_eq!(next().await, Event::Connected);
        assert_eq!(changes(&mut mirror, next().await).len(), 1);
        assert!(mirror.synced());

        // The stream ended after the snapshot and comes back with a new one.
        assert_eq!(next().await, Event::Connected);
        mirror.reset();
        assert!(changes(&mut mirror, next().await).is_empty());
        server.manager.feed.put("configs//a", config("2"));
        assert_eq!(changes(&mut mirror, next().await)[0].put.as_deref(), Some(&config("2")));

        let csr = workload_message::Msg::CsrPem("csr".into());
        out.send(v1::WorkloadMessage { msg: Some(csr), ..Default::default() }).await.unwrap();
        assert_eq!(next().await, Event::Update(update(workload_update::Msg::CertPem("csr for dns".into()))));

        // Shutdown does not wait for streams that never end.
        server.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(8), server.task).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn standbys_name_the_leader() {
        let server = serve().await;
        let (transport, config) =
            atellar_pki::connect(&server.workload.ca_pem, &server.workload.manager, None).unwrap();
        let public = v1::ManagerServiceClient::new(transport.clone(), config.clone());
        let err = public.register_node(Default::default()).await.unwrap_err();
        assert_eq!((leader(&err), err.code), (Some("m:2"), ErrorCode::Unavailable));
        let err = public.renew_node(Default::default()).await.unwrap_err();
        assert_eq!((leader(&err), err.code), (None, ErrorCode::Unauthenticated));

        let client = v1::ManagerServiceClient::new(Bearer::new(transport, server.workload.token.clone()), config);
        client.renew_node(Default::default()).await.unwrap();
        let err = client.sync().await.unwrap().message().await.unwrap_err();
        assert_eq!((leader(&err), err.code), (Some("m:2"), ErrorCode::Unavailable));
    }

    #[tokio::test]
    async fn trusts_only_the_ca() {
        let server = serve().await;
        let other = Pki::default();
        let (transport, config) = atellar_pki::connect(other.ca.pem(), &server.workload.manager, None).unwrap();
        let err = v1::ManagerServiceClient::new(transport, config).register_node(Default::default()).await.unwrap_err();
        assert_eq!((leader(&err), err.code), (None, ErrorCode::Unavailable));
    }
}
