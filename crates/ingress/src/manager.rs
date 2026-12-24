use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use arc_swap::ArcSwap;
use atellar_api::v1;
use atellar_api::v1::__buffa::oneof::{workload_message, workload_update};
use atellar_pki::{Issued, KeyPair};
use atellar_stream::{Event, Mirror, Workload};
use tokio::sync::{Mutex, Notify, mpsc};
use tokio::time::timeout;

use crate::table::Table;

/// The time the Manager gets to sign a tunnel certificate.
const ISSUE_TIMEOUT: Duration = Duration::from_secs(30);

/// The link to the Manager, open while [`Manager::follow`] runs. The last
/// table keeps being served while the Manager is unreachable.
pub struct Manager {
    table: Arc<ArcSwap<Table>>,
    /// Told after every change of the table.
    pub changed: Notify,
    out: mpsc::Sender<v1::WorkloadMessage>,
    /// Tunnel certificates. One request at a time waits for its answer.
    certificates: Mutex<mpsc::Receiver<String>>,
}

/// The ends of a [`Manager`]'s channels that its stream uses.
pub struct Stream {
    out: mpsc::Receiver<v1::WorkloadMessage>,
    certificates: mpsc::Sender<String>,
    leases: mpsc::Sender<String>,
}

impl Manager {
    /// Also returns the granted ACME leases, by host.
    pub fn new(table: Arc<ArcSwap<Table>>) -> (Self, Stream, mpsc::Receiver<String>) {
        let (out, out_receiver) = mpsc::channel(1);
        let (certificates_sender, certificates) = mpsc::channel(4);
        let (leases_sender, leases) = mpsc::channel(64);
        let manager = Self { table, changed: Notify::new(), out, certificates: Mutex::new(certificates) };
        (manager, Stream { out: out_receiver, certificates: certificates_sender, leases: leases_sender }, leases)
    }

    /// Keeps the table in sync with the Manager. After a reconnect the old
    /// table stays until the new snapshot is complete.
    pub async fn follow(&self, workload: &Workload, stream: Stream) -> Result<()> {
        let mut mirror = Mirror::default();
        let handle = |event| {
            let changes = match event {
                Event::Connected => return mirror.reset(),
                Event::Update(update) => match update.msg {
                    Some(workload_update::Msg::Changes(changes)) => *changes,
                    // Answers nobody has room for are asked for again.
                    Some(workload_update::Msg::CertPem(pem)) => return drop(stream.certificates.try_send(pem)),
                    Some(workload_update::Msg::Lease(host)) => return drop(stream.leases.try_send(host)),
                    None => return,
                },
            };
            let was_synced = mirror.synced();
            let changed = !mirror.apply(changes).is_empty();
            if !mirror.synced() || (was_synced && !changed) {
                return;
            }
            self.table.store(Arc::new(Table::new(mirror.items().values(), &self.table.load())));
            if !was_synced {
                tracing::info!(items = mirror.items().len(), "ingress synced");
            }
            self.changed.notify_one();
        };
        workload.subscribe(&["ingress_routes", "certificates", "acme_challenges"], stream.out, handle).await
    }

    /// Queues a message; it waits while the stream is down.
    pub async fn send(&self, msg: impl Into<workload_message::Msg>) -> Result<()> {
        let msg = v1::WorkloadMessage { msg: Some(msg.into()), ..Default::default() };
        self.out.send(msg).await.ok().context("the manager stream ended")
    }

    /// Gets a client certificate for the origin tunnels.
    pub async fn tunnel_certificate(&self) -> Result<Issued> {
        let mut certificates = self.certificates.lock().await;
        let request = atellar_pki::certificate_request()?;
        let answer = async {
            self.send(workload_message::Msg::CsrPem(request.csr_pem)).await?;
            loop {
                let cert_pem = certificates.recv().await.context("the manager stream ended")?;
                // Skips the answer to an earlier request.
                if atellar_pki::certified_key(&cert_pem, &request.key_pem).is_ok() {
                    return anyhow::Ok(cert_pem);
                }
            }
        };
        let cert_pem = timeout(ISSUE_TIMEOUT, answer).await.context("tunnel certificate")??;
        Ok(Issued { cert_pem, key_pem: request.key_pem })
    }

    /// The first tunnel certificate, waiting for the Manager to be reachable.
    pub async fn tunnel_key_pair(&self, ca_pem: &str) -> Result<KeyPair> {
        loop {
            match self.tunnel_certificate().await {
                Ok(issued) => return KeyPair::new(&issued, ca_pem),
                Err(e) => tracing::warn!("ingress: {e:#}"),
            }
        }
    }
}
