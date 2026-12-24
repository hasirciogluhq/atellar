use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use atellar_api::v1;
use tokio::time::sleep;
use tokio_util::task::AbortOnDropHandle;

use crate::joined;
use crate::socket::{Packet, Socket};

/// The largest joined packet.
const BUFFER: usize = 1 << 16;

/// A session whose IPs change is a new session on the same port.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Session {
    port: u16,
    nodes: [IpAddr; 2],
}

/// The sessions this node relays.
#[derive(Default)]
pub struct Relays(HashMap<Session, AbortOnDropHandle<()>>);

impl Relays {
    pub async fn set(&mut self, sessions: &[v1::RelaySession]) -> Result<()> {
        let mut errors = Vec::new();
        let mut wanted = HashSet::new();
        for session in sessions {
            match parse(session) {
                Some(session) => {
                    wanted.insert(session);
                }
                None => errors.push(anyhow!("invalid relay session {session:?}")),
            }
        }
        // Stale sessions first, down to their sockets: a changed session uses
        // the same port.
        for (_, task) in self.0.extract_if(|session, _| !wanted.contains(session)) {
            task.abort();
            let _ = task.await;
        }
        for session in wanted {
            if self.0.contains_key(&session) {
                continue;
            }
            match listen(session.port).await.with_context(|| format!("relay session {}", session.port)) {
                Ok(socket) => {
                    let task = tokio::spawn(serve(socket, Relay::new(session.nodes)));
                    self.0.insert(session, AbortOnDropHandle::new(task));
                }
                Err(e) => errors.push(e),
            }
        }
        joined(errors)
    }
}

fn parse(session: &v1::RelaySession) -> Option<Session> {
    let ip = |s: &str| Some(s.parse::<IpAddr>().ok()?.to_canonical());
    let port = u16::try_from(session.port).ok().filter(|p| *p != 0)?;
    Some(Session { port, nodes: [ip(&session.a_ip)?, ip(&session.b_ip)?] })
}

async fn listen(port: u16) -> std::io::Result<Socket> {
    let socket = Socket::bind(port).await?;
    socket.set_bulk()?;
    Ok(socket)
}

/// Copies packets between the two nodes of a session, from the local address
/// they arrived on (the relay address both nodes use).
async fn serve(socket: Socket, mut relay: Relay) {
    let mut buf = vec![0; BUFFER];
    loop {
        match socket.recv(&mut buf).await {
            Ok(packet) => {
                if let Some(to) = relay.forward(packet.from, Instant::now()) {
                    send(&socket, &buf[..packet.len], &packet, to).await;
                }
            }
            // It could repeat.
            Err(_) => sleep(Duration::from_millis(10)).await,
        }
    }
}

/// Passes a packet on. Errors are lost packets, which WireGuard copes with.
async fn send(socket: &Socket, data: &[u8], packet: &Packet, to: SocketAddr) {
    let joined = packet.segment.filter(|size| data.len() > usize::from(*size));
    if socket.send(data, joined, packet.to, to).await.is_err()
        && let Some(size) = joined
    {
        // Joined packets cannot take a route with a smaller MTU or some
        // devices; single ones can.
        for data in data.chunks(size.into()) {
            let _ = socket.send(data, None, packet.to, to).await;
        }
    }
}

/// The state of a session: each node's source IP and the endpoint learned from
/// its packets.
struct Relay([Slot; 2]);

struct Slot {
    ip: IpAddr,
    seen: Option<(SocketAddr, Instant)>,
}

impl Relay {
    fn new(nodes: [IpAddr; 2]) -> Self {
        Self(nodes.map(|ip| Slot { ip, seen: None }))
    }

    /// Learns the sender of a packet and returns where to copy it. Packets from
    /// other IPs are dropped. A new port on a node's IP replaces its endpoint
    /// (NAT rebinding). When both nodes share one IP (behind one NAT) the new
    /// port replaces the empty or the longer silent endpoint; a wrong guess
    /// heals with the other node's next packet, which then replaces the stale
    /// one.
    fn forward(&mut self, from: SocketAddr, now: Instant) -> Option<SocketAddr> {
        let known = self.0.iter().position(|s| s.seen.is_some_and(|(endpoint, _)| endpoint == from));
        let sender = known.or_else(|| {
            let of_its_ip = (0..2).filter(|i| self.0[*i].ip == from.ip());
            of_its_ip.min_by_key(|i| self.0[*i].seen.map(|(_, at)| at))
        })?;
        self.0[sender].seen = Some((from, now));
        self.0[1 - sender].seen.map(|(endpoint, _)| endpoint)
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use tokio::time::timeout;

    use super::*;

    #[test]
    fn learns_endpoints() {
        const SECOND: Duration = Duration::from_secs(1);
        /// A packet's source and where it goes; "" is nowhere.
        type Step = (&'static str, &'static str);
        let cases: [(&str, [&str; 2], &[Step]); 5] = [
            (
                "distinct IPs",
                ["1.1.1.1", "2.2.2.2"],
                &[
                    ("1.1.1.1:51820", ""), // the other node is not learned yet
                    ("2.2.2.2:51820", "1.1.1.1:51820"),
                    ("1.1.1.1:51820", "2.2.2.2:51820"),
                    ("3.3.3.3:51820", ""),
                ],
            ),
            (
                "NAT rebinding",
                ["1.1.1.1", "2.2.2.2"],
                &[
                    ("1.1.1.1:51820", ""),
                    ("2.2.2.2:51820", "1.1.1.1:51820"),
                    ("1.1.1.1:40000", "2.2.2.2:51820"),
                    ("2.2.2.2:51820", "1.1.1.1:40000"),
                ],
            ),
            (
                "one NAT",
                ["1.1.1.1", "1.1.1.1"],
                &[
                    ("1.1.1.1:1000", ""),
                    ("1.1.1.1:2000", "1.1.1.1:1000"),
                    ("1.1.1.1:1000", "1.1.1.1:2000"),
                    ("1.1.1.1:2000", "1.1.1.1:1000"),
                ],
            ),
            (
                "one NAT rebinding heals",
                ["1.1.1.1", "1.1.1.1"],
                &[
                    ("1.1.1.1:1000", ""),
                    ("1.1.1.1:2000", "1.1.1.1:1000"),
                    ("1.1.1.1:1000", "1.1.1.1:2000"),
                    // 2000 becomes 3000 and replaces the longer silent endpoint, 2000.
                    ("1.1.1.1:3000", "1.1.1.1:1000"),
                    ("1.1.1.1:1000", "1.1.1.1:3000"),
                ],
            ),
            (
                "one NAT wrong guess heals",
                ["1.1.1.1", "1.1.1.1"],
                &[
                    ("1.1.1.1:1000", ""),
                    ("1.1.1.1:2000", "1.1.1.1:1000"),
                    // 2000 becomes 3000 but replaces 1000, the longer silent one.
                    ("1.1.1.1:3000", "1.1.1.1:2000"),
                    // 1000 is unknown again and replaces 2000, the stale endpoint.
                    ("1.1.1.1:1000", "1.1.1.1:3000"),
                    ("1.1.1.1:3000", "1.1.1.1:1000"),
                ],
            ),
        ];
        for (name, nodes, steps) in cases {
            let mut relay = Relay::new(nodes.map(|ip| ip.parse().unwrap()));
            let mut now = Instant::now();
            for (i, (from, to)) in steps.iter().enumerate() {
                now += SECOND;
                assert_eq!(relay.forward(from.parse().unwrap(), now), to.parse().ok(), "{name}: step {i}");
            }
        }
    }

    #[test]
    fn parses_sessions() {
        let session =
            |port, a: &str, b: &str| v1::RelaySession { port, a_ip: a.into(), b_ip: b.into(), ..Default::default() };
        for (session, ok) in [
            (session(51900, "1.1.1.1", "fd00::1"), true),
            (session(0, "1.1.1.1", "2.2.2.2"), false),
            (session(65536, "1.1.1.1", "2.2.2.2"), false),
            (session(51900, "", "2.2.2.2"), false),
        ] {
            assert_eq!(parse(&session).is_some(), ok, "{session:?}");
        }
    }

    /// Relays between two sockets behind one IP (loopback): the endpoints are
    /// told apart by port and packets pass unchanged, joined ones too.
    #[tokio::test]
    async fn copies_packets() {
        const NODE: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let socket = Socket::bind(0).await.unwrap();
        // The receive buffer needs a privilege, so not `listen`.
        let _ = socket.set_bulk();
        let addr = SocketAddr::new(NODE, socket.port());
        let _relay = AbortOnDropHandle::new(tokio::spawn(serve(socket, Relay::new([NODE; 2]))));
        let (a, b) = (Socket::bind(0).await.unwrap(), Socket::bind(0).await.unwrap());
        let receives = async |socket: &Socket, want: &[u8]| {
            let mut buf = [0; 2048];
            let packet = timeout(Duration::from_secs(1), socket.recv(&mut buf)).await.expect("no packet").unwrap();
            assert_eq!((&buf[..packet.len], packet.from), (want, addr));
        };
        // Learns a, nothing to forward to.
        a.send(b"hello", None, None, addr).await.unwrap();
        sleep(Duration::from_millis(50)).await;
        b.send(b"\x04ciphertext\x00\xff", None, None, addr).await.unwrap();
        receives(&a, b"\x04ciphertext\x00\xff").await;

        let packets: Vec<u8> = (0..3400).map(|i| (i / 13) as u8).collect();
        a.send(&packets, Some(1400), None, addr).await.unwrap();
        for packet in packets.chunks(1400) {
            receives(&b, packet).await;
        }
    }
}
