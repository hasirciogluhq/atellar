//! The node's namespace-aware DNS server. Containers ask 169.254.1.53 or
//! fd00:a7e1::53; names in the cluster domain resolve in the asking
//! container's namespace, everything else goes to the node's upstream
//! resolvers.
#![cfg(target_os = "linux")]

mod records;
mod resolver;
mod server;
mod socket;
#[cfg(test)]
mod tests;

use std::io;
use std::net::{IpAddr, SocketAddr, SocketAddrV6};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use arc_swap::ArcSwapOption;
use atellar_api::v1::__buffa::oneof::workload_update::Msg;
use atellar_datapath::Endpoints;
use atellar_endpoint::{DNS4, DNS6};
use atellar_stream::{Event, Mirror, Workload};
use hickory_proto::rr::Name;
use nix::net::if_::if_nametoindex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::records::Records;
use crate::resolver::Resolver;
use crate::server::Server;
use crate::socket::Sockets;

/// Read in order: systemd-resolved's list of the real upstreams first, so
/// queries skip its local stub.
const RESOLV_CONFS: [&str; 2] = ["/run/systemd/resolve/resolv.conf", "/etc/resolv.conf"];

pub struct Config {
    /// The cluster domain, such as `atellar.internal`.
    pub domain: String,
    /// Where the agent pins the datapath maps.
    pub pin_dir: PathBuf,
    pub workload: Workload,
}

/// Serves DNS until `shutdown`, following the records of the Manager. The last
/// records keep being served while the Manager is unreachable.
pub async fn run(config: Config, shutdown: CancellationToken) -> Result<()> {
    let mut domain = Name::from_ascii(&config.domain).with_context(|| format!("domain {:?}", config.domain))?;
    domain.set_fqdn(true);
    let upstreams = upstreams(&RESOLV_CONFS)?;
    let endpoints = Endpoints::open(&config.pin_dir).context("open the agent's endpoints map")?;
    let sockets = Sockets::open()?;
    tracing::info!(%domain, ?upstreams, "dns serving");
    let resolver = Arc::new(Resolver { domain, upstreams, records: ArcSwapOption::empty() });
    let server = Server { resolver: resolver.clone(), endpoints };
    tokio::select! {
        result = follow(&config.workload, &resolver) => result,
        () = server.serve(sockets) => unreachable!("the server never ends"),
        () = shutdown.cancelled() => Ok(()),
    }
}

/// Keeps the records in sync with the Manager. After a reconnect the old
/// records stay until the new snapshot is complete.
async fn follow(workload: &Workload, resolver: &Resolver) -> Result<()> {
    let (_, nothing_to_send) = mpsc::channel(1);
    let mut mirror = Mirror::default();
    workload
        .subscribe(&["namespaces", "dns_records"], nothing_to_send, |event| {
            let changes = match event {
                Event::Connected => return mirror.reset(),
                Event::Update(update) => match update.msg {
                    Some(Msg::Changes(changes)) => *changes,
                    _ => return,
                },
            };
            let was_synced = mirror.synced();
            let changed = !mirror.apply(changes).is_empty();
            if !mirror.synced() || (was_synced && !changed) {
                return;
            }
            let records = Records::new(mirror.items().values().map(|r| &**r));
            resolver.records.store(Some(Arc::new(records)));
            if !was_synced {
                tracing::info!(items = mirror.items().len(), "dns records synced");
            }
        })
        .await
}

/// The nameservers of the first resolv.conf that exists, without the server's
/// own addresses. Loopback resolvers stay: the server runs in the host network
/// namespace and reaches them.
fn upstreams(paths: &[impl AsRef<Path>]) -> Result<Vec<SocketAddr>> {
    for path in paths.iter().map(AsRef::as_ref) {
        let text = match std::fs::read_to_string(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            text => text.with_context(|| path.display().to_string())?,
        };
        let upstreams: Vec<_> = text
            .lines()
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                (words.next()? == "nameserver").then(|| words.next())?.and_then(nameserver)
            })
            .filter(|a| a.ip() != DNS4 && a.ip() != DNS6)
            .collect();
        if upstreams.is_empty() {
            bail!("{} has no upstream nameserver", path.display());
        }
        return Ok(upstreams);
    }
    bail!("no resolv.conf found")
}

/// Parses a nameserver address, which may be link-local with a zone.
fn nameserver(addr: &str) -> Option<SocketAddr> {
    let (ip, zone) = addr.split_once('%').unwrap_or((addr, "0"));
    match ip.parse().ok()? {
        IpAddr::V4(ip) => Some((ip, 53).into()),
        IpAddr::V6(ip) => {
            let scope = zone.parse().or_else(|_| if_nametoindex(zone)).ok()?;
            Some(SocketAddrV6::new(ip, 53, 0, scope).into())
        }
    }
}
