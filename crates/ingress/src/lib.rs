//! The edge proxy (`atellar ingress`), a system DaemonSet on ingress nodes:
//! HTTPS with certificates from ACME, HTTP to HTTPS redirects and TCP
//! listeners. It holds only what its Manager pushes (routes, certificates, ACME
//! challenges) and reaches backends in any cluster through origin tunnels to
//! their nodes.
#![cfg(target_os = "linux")]

mod acme;
mod connections;
mod http;
mod manager;
mod proxy;
mod table;
mod tcp;

use std::sync::Arc;

use anyhow::Result;
use arc_swap::ArcSwap;
use atellar_origin::Dialer;
use atellar_stream::Workload;
use tokio::sync::mpsc;
use tokio::time::interval;
use tokio_util::sync::CancellationToken;

pub use crate::acme::Config as AcmeConfig;
use crate::acme::{Acme, LEASE_RENEW};
use crate::connections::{Tasks, accept};
use crate::http::{Https, serve_plain};
use crate::manager::Manager;
use crate::proxy::Proxy;
use crate::table::Table;
use crate::tcp::Listeners;

pub struct Config {
    /// Listen address for ACME HTTP-01 and redirects, such as `:80`.
    pub http: String,
    /// Listen address for HTTPS, such as `:443`.
    pub https: String,
    pub acme: AcmeConfig,
    pub workload: Workload,
}

/// Serves until `shutdown`, following the routes of the Manager. The last
/// routes and certificates keep being served while the Manager is unreachable.
/// On shutdown the listeners close and current requests get a few seconds to
/// finish.
pub async fn run(config: Config, shutdown: CancellationToken) -> Result<()> {
    let tasks = Tasks::default();
    let _guard = tasks.guard();
    let table = Arc::new(ArcSwap::from_pointee(Table::default()));
    let (manager, stream, leases) = Manager::new(table.clone());
    let manager = Arc::new(manager);
    tokio::select! {
        result = manager.follow(&config.workload, stream) => return result,
        result = serve(&config, &manager, &table, leases, &tasks) => return result,
        () = shutdown.cancelled() => {}
    }
    tasks.drain().await;
    Ok(())
}

/// Serves until dropped, which closes the listeners.
async fn serve(
    config: &Config,
    manager: &Arc<Manager>,
    table: &Arc<ArcSwap<Table>>,
    leases: mpsc::Receiver<String>,
    tasks: &Tasks,
) -> Result<()> {
    let acme = Acme::new(config.acme.clone(), manager.clone(), table.clone())?;
    let ca_pem = &config.workload.ca_pem;
    let key_pair = manager.tunnel_key_pair(ca_pem).await?;
    let proxy = Arc::new(Proxy::new(Dialer::new(&key_pair, ca_pem)?, tasks.clone()));
    let https = Arc::new(Https::new(table.clone(), proxy.clone(), tasks.clone())?);
    let (http_listener, https_listener) =
        (atellar_pki::listen(&config.http).await?, atellar_pki::listen(&config.https).await?);
    tracing::info!(http = %http_listener.local_addr()?, https = %https_listener.local_addr()?, "ingress serving");
    tokio::select! {
        never = accept(http_listener, tasks, |tcp, _| serve_plain(tcp, table.clone(), tasks.clone())) => never,
        never = accept(https_listener, tasks, |tcp, client| {
            https.clone().serve(tcp, client.ip().to_canonical())
        }) => never,
        never = key_pair.keep_renewed(|| manager.tunnel_certificate()) => never,
        never = watch(manager, table, &proxy, acme, leases, tasks) => never,
    }
}

/// Follows changes of the table and ACME leases: opens and closes TCP listeners
/// and asks for the leases of hosts that need a certificate.
async fn watch(
    manager: &Manager,
    table: &Arc<ArcSwap<Table>>,
    proxy: &Arc<Proxy>,
    mut acme: Acme,
    mut leases: mpsc::Receiver<String>,
    tasks: &Tasks,
) -> ! {
    let mut listeners = Listeners::default();
    let mut tick = interval(LEASE_RENEW);
    loop {
        tokio::select! {
            Some(host) = leases.recv() => {
                acme.granted(host);
                continue;
            }
            () = manager.changed.notified() => {}
            _ = tick.tick() => proxy.sweep(),
        }
        listeners.sync(table, proxy, tasks).await;
        acme.request_leases().await;
    }
}
