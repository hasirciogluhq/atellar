//! The edge proxy (`atellar ingress`), a system DaemonSet on ingress nodes:
//! HTTPS with certificates from ACME or Secrets, HTTP to HTTPS redirects and TCP
//! listeners. It holds only what its Manager pushes (routes, certificates, ACME
//! challenges) and reaches backends in any cluster through origin tunnels to
//! their nodes.
#![cfg(target_os = "linux")]

mod acme;
mod connections;
mod http;
mod manager;
mod metrics;
mod options;
mod proxy;
mod rate_limit;
mod table;
mod tcp;
mod upstream;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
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
use crate::http::Server;
use crate::manager::Manager;
use crate::proxy::Proxy;
use crate::table::Table;
use crate::tcp::Listeners;

const METRICS_PORT: u16 = 7475;

pub struct Config {
    /// Listen address for ACME HTTP-01 and redirects, such as `:80`.
    pub http: String,
    /// Listen address for HTTPS, such as `:443`.
    pub https: String,
    /// Listen address of the Prometheus metrics, which must not be public;
    /// empty for port 7475 of the node's backbone IP.
    pub metrics: String,
    pub acme: AcmeConfig,
    pub workload: Workload,
}

impl Config {
    fn metrics_addr(&self) -> String {
        if !self.metrics.is_empty() {
            return self.metrics.clone();
        }
        // A node without a backbone IP keeps its metrics to itself.
        let ip = self.workload.backbone_ip.parse().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        SocketAddr::new(ip, METRICS_PORT).to_string()
    }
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
    let metrics = config.metrics_addr();
    let server = Arc::new(Server::new(table.clone(), proxy.clone(), tasks.clone())?);
    let (http_listener, https_listener) =
        (atellar_pki::listen(&config.http).await?, atellar_pki::listen(&config.https).await?);
    tracing::info!(http = %http_listener.local_addr()?, https = %https_listener.local_addr()?, "ingress serving");
    tokio::select! {
        never = accept(http_listener, tasks, |tcp, client| server.clone().serve_plain(tcp, client)) => never,
        never = accept(https_listener, tasks, |tcp, client| server.clone().serve(tcp, client)) => never,
        never = metrics::serve(&metrics, table, tasks) => never,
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
            _ = tick.tick() => {
                proxy.sweep();
                table.load().ingresses.values().filter_map(|i| i.limiter.as_ref()).for_each(|l| l.sweep());
            }
        }
        listeners.sync(table, proxy, tasks).await;
        acme.request_leases().await;
    }
}
