//! Connects a node to its peers: the backbone dummy device with the node's
//! backbone IP, the WireGuard device and its peers, the kernel routes to peer
//! backbone IPs, probing, and the relay forwarder.
//!
//! Hole punching needs nothing beyond WireGuard itself. For a pair behind NAT
//! on both sides the Manager pushes each side the other's NAT-mapped endpoint
//! (as a public peer observed it) with keepalive. Both kernels then send
//! handshake initiations to each other's mapping: on setting the keepalive,
//! every 5 s while a handshake is pending, and on every persistent keepalive
//! and probe after that. The outgoing packets open each NAT for the other
//! side's packets, which works for NATs with endpoint-independent mapping; a
//! symmetric NAT never answers and the Manager falls back to a relay. Once
//! authenticated packets arrive WireGuard roams to their source, so
//! [`Backbone::set_peers`] sets an endpoint only when the Manager changes it.
#![cfg(target_os = "linux")]

mod key;
mod peer;
mod probe;
mod relay;
mod routes;
mod socket;
mod standing;
#[cfg(test)]
mod tests;
mod wireguard;

use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use atellar_api::v1;
use atellar_datapath::{Node, NodePath};
use atellar_endpoint::rtnl::Rtnl;
use rtnetlink::packet_route::link::InfoKind;
use rtnetlink::{LinkDummy, LinkWireguard};
use tokio::task::JoinSet;
use tracing::warn;

pub use key::PrivateKey;
use peer::{Path, Peer};
pub use probe::PROBE_PORT;
use probe::Prober;
use relay::Relays;
use routes::Route;
#[cfg(feature = "testing")]
pub use standing::Standings;
#[cfg(not(feature = "testing"))]
use standing::Standings;
pub use standing::{Answer, Standing};
use wireguard::{Wireguard, changes};

/// The UDP port of every node's WireGuard device.
pub const WIREGUARD_PORT: u16 = 51820;

const BACKBONE_DEVICE: &str = "atl-bb";
const WIREGUARD_DEVICE: &str = "atl-wg";
/// The 1500 byte underlay minus the WireGuard overhead over IPv6 (40 IP, 8 UDP,
/// 32 WireGuard). Encapsulated container packets need 1329 + 36 = 1365.
const MTU: u32 = 1420;

/// The node side of the backbone.
pub struct Backbone {
    ip: Ipv4Addr,
    key: PrivateKey,
    rtnl: Rtnl,
    wireguard: Wireguard,
    /// Index of the WireGuard device.
    device: AtomicU32,
    prober: Prober,
    standings: Arc<Standings>,
    relays: tokio::sync::Mutex<Relays>,
    /// The peers in effect once they are set; held while they change.
    peers: tokio::sync::Mutex<Option<Vec<Peer>>>,
    nodes: Mutex<HashMap<Ipv4Addr, Node>>,
    /// Drives the netlink sockets.
    _connections: JoinSet<()>,
}

impl Backbone {
    /// Sets up the devices in the network namespace of the calling thread and
    /// starts answering and sending probes. Existing devices, sessions and
    /// routes are kept, so a restarted agent does not interrupt traffic; they
    /// also stay when the backbone is dropped, which stops probing and
    /// relaying.
    pub async fn open(ip: Ipv4Addr, key: &PrivateKey) -> Result<Self> {
        let mut connections = JoinSet::new();
        let (connection, rtnl) = Rtnl::connect()?;
        connections.spawn(connection);
        let (connection, wireguard) = Wireguard::connect(WIREGUARD_DEVICE)?;
        connections.spawn(connection);
        let device = set_up(ip, key, &rtnl, &wireguard).await.context("set up backbone devices")?;
        let standings = Arc::new(Standings::default());
        Ok(Self {
            ip,
            key: key.clone(),
            rtnl,
            wireguard,
            device: device.into(),
            prober: Prober::start(standings.clone()).await.context("probing")?,
            standings,
            relays: Default::default(),
            peers: Default::default(),
            nodes: Default::default(),
            _connections: connections,
        })
    }

    /// Creates devices that somebody deleted again. [`Backbone::set_peers`] then
    /// restores the rest.
    pub async fn repair(&self) -> Result<()> {
        let device = set_up(self.ip, &self.key, &self.rtnl, &self.wireguard).await.context("backbone devices")?;
        self.device.store(device, Ordering::Relaxed);
        Ok(())
    }

    /// Whether somebody changed the peers of the WireGuard device, of which the
    /// kernel does not tell.
    pub async fn altered(&self) -> bool {
        let peers = self.peers.lock().await;
        let Some(peers) = &*peers else { return false };
        self.wireguard.device().await.is_ok_and(|d| !changes(peers, &d.peers, peers).is_empty())
    }

    /// Makes the WireGuard peers, backbone routes and probe targets match
    /// `peers`. What did not change is not touched. Invalid peers are skipped
    /// and reported in the error; the valid ones are still applied.
    pub async fn set_peers(&self, peers: &[v1::Peer]) -> Result<()> {
        let mut errors = Vec::new();
        let mut wanted: Vec<Peer> = Vec::new();
        let (mut ips, mut keys) = (HashSet::new(), HashSet::new());
        for peer in peers {
            let parsed = Peer::parse(peer).and_then(|p| {
                if ips.contains(&p.ip) || p.key().is_some_and(|key| keys.contains(key)) {
                    bail!("duplicate backbone IP or public key");
                }
                Ok(p)
            });
            match parsed {
                Ok(p) => {
                    ips.insert(p.ip);
                    keys.extend(p.key().copied());
                    wanted.push(p);
                }
                Err(e) => errors.push(e.context(format!("peer {}", peer.node))),
            }
        }

        let mut current = self.peers.lock().await;
        errors.extend(self.set_wireguard(&wanted, current.as_deref().unwrap_or_default()).await.err());
        errors.extend(self.set_routes(&wanted).await);
        self.prober.set_targets(&wanted);
        self.standings.set_peers(wanted.iter().map(|p| (p.ip, p.node.clone())).collect());
        *current = Some(wanted);
        joined(errors)
    }

    async fn set_wireguard(&self, wanted: &[Peer], previous: &[Peer]) -> Result<()> {
        let device = self.wireguard.device().await?;
        self.wireguard.change_peers(changes(wanted, &device.peers, previous)).await
    }

    async fn set_routes(&self, wanted: &[Peer]) -> Vec<anyhow::Error> {
        let mut errors = Vec::new();
        let mut routes = Vec::new();
        let mut nodes = HashMap::new();
        for peer in wanted {
            match self.route(peer).await {
                Ok(route) => {
                    let path = if route.via.is_some() { NodePath::UNDERLAY } else { NodePath::WIREGUARD };
                    nodes.insert(peer.ip, Node { path, ifindex: route.device });
                    routes.push(route);
                }
                Err(e) => errors.push(e.context(format!("peer {}", peer.node))),
            }
        }
        *self.nodes.lock().unwrap_or_else(PoisonError::into_inner) = nodes;
        match routes::list(&self.rtnl).await {
            Ok(existing) => {
                let (set, delete) = routes::changes(&routes, &existing);
                for route in delete {
                    errors.extend(self.rtnl.delete_route(route.message()).await.err());
                }
                for route in set {
                    let result = self.rtnl.set_route(route.message()).await;
                    errors.extend(result.with_context(|| format!("route to {}", route.to)).err());
                }
            }
            Err(e) => errors.push(e),
        }
        errors
    }

    /// The kernel route to a peer's backbone IP. The next hop must be on a
    /// directly connected underlay: a router in between does not know backbone
    /// IPs.
    async fn route(&self, peer: &Peer) -> Result<Route> {
        let (device, via) = match peer.path {
            Path::Wireguard { .. } => (self.device.load(Ordering::Relaxed), None),
            Path::Underlay { via } => {
                let connected = routes::connected_device(&self.rtnl.route_to(via).await?);
                (
                    connected.with_context(|| format!("next hop {via} is not on a directly connected underlay"))?,
                    Some(via),
                )
            }
        };
        Ok(Route { to: peer.ip, device, via, source: Some(self.ip) })
    }

    /// Makes the node relay exactly `sessions`: each listens on its UDP port
    /// and copies WireGuard packets between the two nodes as they are.
    pub async fn set_relays(&self, sessions: &[v1::RelaySession]) -> Result<()> {
        self.relays.lock().await.set(sessions).await
    }

    /// The peers for the datapath, by backbone IP: the path and the device
    /// their packets arrive on.
    pub fn nodes(&self) -> HashMap<Ipv4Addr, Node> {
        self.nodes.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Sets what the node answers its peers about its contact with the Manager.
    pub fn set_standing(&self, standing: Standing) {
        self.standings.set_own(standing);
    }

    /// Asks every peer about its contact with the Manager. A node that is not
    /// `fenced` asks the peers to speak for it.
    pub fn ask_peers(&self, fenced: bool) {
        self.prober.ask(fenced);
    }

    /// The last answer of every peer.
    pub fn answers(&self) -> HashMap<String, Answer> {
        self.standings.answers()
    }

    /// The peers that asked since `since` to be spoken for.
    pub fn askers(&self, since: Instant) -> Vec<String> {
        self.standings.askers(since)
    }

    /// The state of every peer: up and round trip time from probes of its
    /// backbone IP over the path, the WireGuard endpoint of direct peers (a NAT
    /// mapping when the peer is behind NAT) and the candidates that answered
    /// probes.
    pub async fn health(&self) -> Vec<v1::PeerState> {
        let peers = self.peers.lock().await;
        let device = self.wireguard.device().await.unwrap_or_else(|e| {
            warn!("{e:#}");
            Default::default()
        });
        let endpoints = device.peers.into_iter().filter_map(|p| Some((p.key, p.endpoint?))).collect();
        self.prober.health(peers.as_deref().unwrap_or_default(), &endpoints)
    }
}

/// Creates the devices or adjusts what differs, and returns the index of the
/// WireGuard device.
async fn set_up(ip: Ipv4Addr, key: &PrivateKey, rtnl: &Rtnl, wireguard: &Wireguard) -> Result<u32> {
    let dummy = LinkDummy::new(BACKBONE_DEVICE).build();
    let backbone = rtnl.ensure_link(BACKBONE_DEVICE, InfoKind::Dummy, dummy).await?;
    rtnl.add_address(backbone.index, ip.into()).await?;
    for old in rtnl.ipv4_addresses(backbone.index).await? {
        if old != ip {
            rtnl.delete_address(backbone.index, old.into()).await?;
        }
    }
    let message = LinkWireguard::new(WIREGUARD_DEVICE).mtu(MTU).build();
    let link = rtnl.ensure_link(WIREGUARD_DEVICE, InfoKind::Wireguard, message).await?;
    let device = wireguard.device().await?;
    if device.public_key != Some(key.public()) || device.port != WIREGUARD_PORT {
        wireguard.configure(key, WIREGUARD_PORT).await?;
    }
    rtnl.adjust_link(&backbone, None, None, None).await?;
    rtnl.adjust_link(&link, Some(MTU), None, None).await?;
    Ok(link.index)
}

/// Fails with all of `errors`, if any.
fn joined<E: Display>(errors: Vec<E>) -> Result<()> {
    if errors.is_empty() {
        return Ok(());
    }
    let errors: Vec<_> = errors.iter().map(|e| format!("{e:#}")).collect();
    Err(anyhow!(errors.join("; ")))
}
