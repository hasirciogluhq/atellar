//! The streams of the system workloads: DNS and ingress.

use std::sync::Arc;
use std::time::Duration;

use atellar_api::v1;
use connectrpc::{ConnectError, InboundStream, ServiceResult, ServiceStream};
use futures::StreamExt;
use tokio::time::timeout;
use v1::__buffa::oneof::{workload_message, workload_update};

use crate::connection::Connection;
use crate::feeds::subscriber;
use crate::manager::{Manager, relayed};

const ACME_TIMEOUT: Duration = Duration::from_secs(10);

/// The open stream of one system workload instance.
pub struct Workload {
    pub kinds: Vec<String>,
    pub connection: Connection<v1::WorkloadUpdate>,
}

impl AsRef<Connection<v1::WorkloadUpdate>> for Workload {
    fn as_ref(&self) -> &Connection<v1::WorkloadUpdate> {
        &self.connection
    }
}

fn update(msg: impl Into<workload_update::Msg>) -> v1::WorkloadUpdate {
    v1::WorkloadUpdate { msg: Some(msg.into()), ..Default::default() }
}

impl Manager {
    /// Serves a system workload: it names the kinds it needs first, then gets
    /// them and may ask for its certificate. The ingress also runs ACME through
    /// it: leases, challenges and certificates go to the Hub and come back to
    /// every ingress through the feeds.
    pub async fn serve_workload(
        self: Arc<Self>,
        name: String,
        mut messages: InboundStream<v1::WorkloadMessage>,
    ) -> ServiceResult<ServiceStream<v1::WorkloadUpdate>> {
        let first = messages.next().await.transpose()?.and_then(|m| m.to_owned_message().msg);
        let Some(workload_message::Msg::Subscribe(subscribe)) = first else {
            return Err(ConnectError::invalid_argument("the first message must be subscribe"));
        };
        let v1::Subscribe { kinds, node, .. } = *subscribe;
        if let Some(kind) = kinds.iter().find(|k| subscriber(k) != Some(name.as_str())) {
            return Err(ConnectError::permission_denied(format!("{name} may not subscribe to {kind:?}")));
        }
        let (connection, queued) = Connection::new(self.stop.child_token());
        let workload = Arc::new(Workload { kinds, connection });
        self.live().workloads.push(Arc::downgrade(&workload));
        self.changed();
        let reader = workload.clone();
        let read = async move {
            while let Some(message) = messages.next().await {
                let answer = self.answer(&name, &node, message?.to_owned_message()).await?;
                // Fails only when the stream is gone.
                if let Some(answer) = answer {
                    let _ = reader.connection.out.send(answer).await;
                }
            }
            Ok(())
        };
        Connection::serve(workload, queued, update, read)
    }

    async fn answer(
        &self,
        name: &str,
        node: &str,
        message: v1::WorkloadMessage,
    ) -> Result<Option<v1::WorkloadUpdate>, ConnectError> {
        use workload_message::Msg;
        let msg = message.msg.ok_or_else(|| ConnectError::unimplemented("unsupported message"))?;
        if name != "ingress" && !matches!(msg, Msg::CsrPem(_)) {
            return Err(ConnectError::permission_denied(format!("{name} may only request its certificate")));
        }
        match msg {
            Msg::CsrPem(csr_pem) => {
                let request = v1::IssueCertificateRequest { csr_pem, workload: name.to_owned(), ..Default::default() };
                let issued = self.hub.issue_certificate(request).await.map_err(relayed)?.into_owned();
                return Ok(Some(update(workload_update::Msg::CertPem(issued.cert_pem))));
            }
            Msg::AcquireLease(host) => {
                let request =
                    v1::AcquireAcmeLeaseRequest { host: host.clone(), node: node.to_owned(), ..Default::default() };
                let lease = forward("acquire lease", self.hub.acquire_acme_lease(request)).await;
                return Ok(lease.filter(|l| l.view().granted).map(|_| update(workload_update::Msg::Lease(host))));
            }
            Msg::AcmeChallenge(challenge) => {
                forward("put challenge", self.hub.put_acme_challenge(*challenge)).await;
            }
            Msg::DeleteAcmeChallenge(token) => {
                let request = v1::DeleteAcmeChallengeRequest { token, ..Default::default() };
                forward("delete challenge", self.hub.delete_acme_challenge(request)).await;
            }
            Msg::Certificate(certificate) => {
                forward("put certificate", self.hub.put_certificate(*certificate)).await;
            }
            Msg::Subscribe(_) => return Err(ConnectError::unimplemented("already subscribed")),
        }
        Ok(None)
    }
}

/// Makes one ACME call of the ingress to the Hub. A failure only logs: the
/// ingress sees the outcome in its feed, or gets no lease, and tries again.
async fn forward<T>(what: &str, call: impl Future<Output = Result<T, ConnectError>>) -> Option<T> {
    let error = match timeout(ACME_TIMEOUT, call).await {
        Ok(Ok(answer)) => return Some(answer),
        Ok(Err(e)) => e.to_string(),
        Err(e) => e.to_string(),
    };
    tracing::warn!("ingress acme: {what}: {error}");
    None
}
