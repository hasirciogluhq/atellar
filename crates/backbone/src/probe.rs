//! Probes: `ATLP` followed by 8 bytes, echoed back unchanged from the address
//! they were sent to.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use atellar_api::v1;
use tokio::task::JoinSet;
use tokio::time::sleep;

use crate::peer::{Path, Peer};
use crate::socket::Socket;

/// The UDP port of the probe responder.
pub const PROBE_PORT: u16 = 7474;

const MAGIC: [u8; 4] = *b"ATLP";
const LEN: usize = MAGIC.len() + 8;
const EVERY: Duration = Duration::from_secs(5);
/// A target is reachable while one of its last three probes was answered.
const ANSWERED_WITHIN: Duration = Duration::from_secs(15);
/// The wait after a socket error, which could repeat.
const RETRY_AFTER: Duration = Duration::from_millis(10);

/// Answers the probes of other nodes and probes targets.
pub struct Prober {
    sender: Arc<Sender>,
    _tasks: JoinSet<()>,
}

struct Sender {
    socket: Socket,
    targets: Mutex<HashMap<SocketAddr, Target>>,
}

/// One address the node probes.
#[derive(Clone, Debug)]
struct Target {
    sent: Instant,
    /// The content of the last probe until it is answered.
    pending: Option<u64>,
    answered: Option<Instant>,
    round_trip: Duration,
}

impl Target {
    fn is_answered(&self, now: Instant) -> bool {
        self.answered.is_some_and(|at| now.duration_since(at) < ANSWERED_WITHIN)
    }
}

impl Prober {
    pub async fn start() -> io::Result<Self> {
        let responder = Socket::bind(PROBE_PORT).await?;
        let sender = Arc::new(Sender { socket: Socket::bind(0).await?, targets: Mutex::default() });
        let mut tasks = JoinSet::new();
        tasks.spawn(respond(responder));
        tasks.spawn({
            let sender = sender.clone();
            async move { sender.receive().await }
        });
        tasks.spawn({
            let sender = sender.clone();
            async move {
                loop {
                    sleep(EVERY).await;
                    for (addr, target) in sender.targets().iter_mut() {
                        *target = sender.probe(*addr, Some(target));
                    }
                }
            }
        });
        Ok(Self { sender, _tasks: tasks })
    }

    /// Probes the peers' addresses, new ones right away, and forgets others.
    pub fn set_targets(&self, peers: &[Peer]) {
        let mut targets = self.sender.targets();
        *targets = peers
            .iter()
            .flat_map(addresses)
            .map(|addr| (addr, targets.get(&addr).cloned().unwrap_or_else(|| self.sender.probe(addr, None))))
            .collect();
    }

    pub fn health(&self, peers: &[Peer], endpoints: &HashMap<[u8; 32], SocketAddr>) -> Vec<v1::PeerState> {
        health(peers, &self.sender.targets(), endpoints, Instant::now())
    }
}

/// The addresses probed for a peer: its backbone IP, which measures the path
/// itself (WireGuard, relay or underlay route), then its candidates over the
/// underlay.
fn addresses(peer: &Peer) -> impl Iterator<Item = SocketAddr> {
    std::iter::once((peer.ip, PROBE_PORT).into()).chain(peer.candidates.iter().copied())
}

impl Sender {
    fn targets(&self) -> MutexGuard<'_, HashMap<SocketAddr, Target>> {
        self.targets.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends a new probe and returns the target's state with it.
    fn probe(&self, addr: SocketAddr, previous: Option<&Target>) -> Target {
        let content: u64 = rand::random();
        let mut packet = [0; LEN];
        packet[..MAGIC.len()].copy_from_slice(&MAGIC);
        packet[MAGIC.len()..].copy_from_slice(&content.to_be_bytes());
        let sent = Instant::now();
        // Errors (no route, no WireGuard endpoint yet) show as missing answers.
        let _ = self.socket.try_send(&packet, None, None, addr);
        Target {
            sent,
            pending: Some(content),
            answered: previous.and_then(|t| t.answered),
            round_trip: previous.map_or(Duration::ZERO, |t| t.round_trip),
        }
    }

    /// Takes the answers: the first echo of the last probe from the probed
    /// address counts.
    async fn receive(&self) {
        let mut buf = [0; LEN + 1];
        loop {
            let Ok(packet) = self.socket.recv(&mut buf).await else {
                sleep(RETRY_AFTER).await;
                continue;
            };
            let now = Instant::now();
            let Some(content) = content(&buf[..packet.len]) else { continue };
            if let Some(target) = self.targets().get_mut(&packet.from)
                && target.pending.take_if(|p| *p == content).is_some()
            {
                target.answered = Some(now);
                target.round_trip = now - target.sent;
            }
        }
    }
}

/// The content of a packet that is a probe.
fn content(packet: &[u8]) -> Option<u64> {
    let content = packet.strip_prefix(&MAGIC)?;
    Some(u64::from_be_bytes(content.try_into().ok()?))
}

async fn respond(socket: Socket) {
    let mut buf = [0; LEN + 1];
    loop {
        match socket.recv(&mut buf).await {
            Ok(packet) if content(&buf[..packet.len]).is_some() => {
                // An answer that cannot be sent is a missing answer.
                let _ = socket.send(&buf[..packet.len], None, packet.to, packet.from).await;
            }
            Ok(_) => {}
            Err(_) => sleep(RETRY_AFTER).await,
        }
    }
}

/// The observed endpoint is only reported for direct paths: through a relay it
/// is the relay, over an underlay a private address, neither of which is a NAT
/// mapping other nodes could use.
fn health(
    peers: &[Peer],
    targets: &HashMap<SocketAddr, Target>,
    endpoints: &HashMap<[u8; 32], SocketAddr>,
    now: Instant,
) -> Vec<v1::PeerState> {
    let answered = |addr: &SocketAddr| targets.get(addr).filter(|t| t.is_answered(now));
    let state = |peer: &Peer| {
        let path = answered(&(peer.ip, PROBE_PORT).into());
        let observed = match &peer.path {
            Path::Wireguard { key, direct: true, .. } => endpoints.get(key),
            _ => None,
        };
        v1::PeerState {
            node: peer.node.clone(),
            up: path.is_some(),
            rtt_micros: path.map_or(0, |t| t.round_trip.as_micros() as i64),
            observed_endpoint: observed.map(ToString::to_string).unwrap_or_default(),
            reachable: peer.candidates.iter().filter(|c| answered(c).is_some()).map(ToString::to_string).collect(),
            ..Default::default()
        }
    };
    peers.iter().map(state).collect()
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use tokio::time::timeout;
    use tokio_util::task::AbortOnDropHandle;

    use super::*;

    #[test]
    fn reports_health() {
        let now = Instant::now();
        let ip = Ipv4Addr::new(100, 64, 0, 2);
        let backbone: SocketAddr = (ip, PROBE_PORT).into();
        let candidate: SocketAddr = "10.0.0.2:7474".parse().unwrap();
        let mapped: SocketAddr = "1.2.3.4:40000".parse().unwrap();
        let target = |answered| Target { sent: now, pending: None, answered, round_trip: Duration::from_micros(1500) };
        let fresh = target(now.checked_sub(Duration::from_secs(1)));
        let stale = target(now.checked_sub(ANSWERED_WITHIN));
        let wireguard = |direct| Path::Wireguard { key: [1; 32], endpoint: None, keepalive: false, direct };
        let up = v1::PeerState { node: "n".into(), up: true, rtt_micros: 1500, ..Default::default() };
        let down = v1::PeerState { node: "n".into(), ..Default::default() };
        let (observed, reachable) = (mapped.to_string(), vec![candidate.to_string()]);
        for (name, path, targets, want) in [
            (
                "up direct",
                wireguard(true),
                vec![(backbone, &fresh), (candidate, &fresh)],
                v1::PeerState { observed_endpoint: observed.clone(), reachable: reachable.clone(), ..up.clone() },
            ),
            (
                "never answered",
                wireguard(true),
                vec![(backbone, &target(None))],
                v1::PeerState { observed_endpoint: observed.clone(), ..down.clone() },
            ),
            (
                "stale",
                wireguard(true),
                vec![(backbone, &stale), (candidate, &stale)],
                v1::PeerState { observed_endpoint: observed, ..down.clone() },
            ),
            ("relay hides endpoint", wireguard(false), vec![(backbone, &fresh)], up.clone()),
            (
                "underlay",
                Path::Underlay { via: ip },
                vec![(backbone, &fresh), (candidate, &fresh)],
                v1::PeerState { reachable: reachable.clone(), ..up },
            ),
            ("candidate only", wireguard(false), vec![(candidate, &fresh)], v1::PeerState { reachable, ..down }),
        ] {
            let peer = Peer { node: "n".into(), ip, path, candidates: vec![candidate, mapped] };
            let targets = targets.into_iter().map(|(addr, t)| (addr, t.clone())).collect();
            assert_eq!(health(&[peer], &targets, &HashMap::from([([1; 32], mapped)]), now), [want], "{name}");
        }
    }

    async fn responder() -> (SocketAddr, AbortOnDropHandle<()>) {
        let socket = Socket::bind(0).await.unwrap();
        ((Ipv4Addr::LOCALHOST, socket.port()).into(), AbortOnDropHandle::new(tokio::spawn(respond(socket))))
    }

    #[tokio::test]
    async fn echoes_probes_only() {
        let (addr, _responder) = responder().await;
        let client = Socket::bind(0).await.unwrap();
        for (packet, echoed) in
            [(&b"ATLP12345678"[..], true), (b"ATLP1234567", false), (b"ATLP123456789", false), (b"ATLX12345678", false)]
        {
            client.send(packet, None, None, addr).await.unwrap();
            let mut buf = [0; 64];
            let answer = timeout(Duration::from_millis(200), client.recv(&mut buf)).await;
            assert_eq!(answer.is_ok(), echoed, "{packet:?}");
            if let Ok(answer) = answer {
                let answer = answer.unwrap();
                assert_eq!((&buf[..answer.len], answer.from), (packet, addr));
                assert_eq!(answer.to, Some(Ipv4Addr::LOCALHOST.into()));
            }
        }
    }

    #[tokio::test]
    async fn measures_the_round_trip() {
        let (addr, _responder) = responder().await;
        let sender = Sender { socket: Socket::bind(0).await.unwrap(), targets: Mutex::default() };
        let target = sender.probe(addr, None);
        sender.targets().insert(addr, target);
        let answered = async {
            while !sender.targets()[&addr].is_answered(Instant::now()) {
                sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::select! {
            () = sender.receive() => {}
            result = timeout(Duration::from_secs(2), answered) => result.unwrap(),
        }
        let target = sender.targets()[&addr].clone();
        assert!(target.round_trip > Duration::ZERO);
        // An old probe's echo does not answer the next one.
        assert_eq!(target.pending, None);
        assert!(sender.probe(addr, Some(&target)).pending.is_some());
    }
}
