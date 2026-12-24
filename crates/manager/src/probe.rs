//! Finds out which nodes have a public address: those the Manager reaches on
//! the address it sees them connect from. A node behind NAT or a firewall does
//! not answer.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use atellar_topology::{PROBE_MAGIC, PROBE_PORT};
use futures::future::join_all;
use tokio::net::UdpSocket;
use tokio::time::timeout;

use crate::manager::Manager;

const EVERY: Duration = Duration::from_secs(15);
const ATTEMPTS: usize = 3;
const ATTEMPT_TIMEOUT: Duration = Duration::from_millis(700);

/// Probes every connected node now and then, a new one at once.
pub async fn run(manager: &Manager) -> ! {
    loop {
        let agents: Vec<_> = manager.live().agents.values().filter_map(|a| a.upgrade()).collect();
        let targets: Vec<_> = agents.iter().map(|a| (a.node.clone(), a.observed)).collect();
        let probes = targets.into_iter().map(|(node, addr)| async move {
            let public = match addr {
                Some(addr) => answers(SocketAddr::new(addr, PROBE_PORT)).await.unwrap_or(false),
                None => false,
            };
            (node, addr.filter(|_| public))
        });
        let mut changed = false;
        for (node, public) in join_all(probes).await {
            let mut live = manager.live();
            let old = match public {
                Some(addr) => live.facts.public.insert(node, addr),
                None => live.facts.public.remove(&node),
            };
            changed |= old != public;
        }
        if changed {
            manager.changed();
        }
        let _ = timeout(EVERY, manager.connected.notified()).await;
    }
}

/// Whether the probe responder at `addr` answers.
async fn answers(addr: SocketAddr) -> io::Result<bool> {
    let any: IpAddr = if addr.is_ipv4() { Ipv4Addr::UNSPECIFIED.into() } else { Ipv6Addr::UNSPECIFIED.into() };
    let socket = UdpSocket::bind((any, 0)).await?;
    // Only packets of the peer are received.
    socket.connect(addr).await?;
    let mut probe = [0; 12];
    probe[..4].copy_from_slice(&PROBE_MAGIC);
    probe[4..].copy_from_slice(&rand::random::<[u8; 8]>());
    let mut buf = [0; 64];
    for _ in 0..ATTEMPTS {
        socket.send(&probe).await?;
        if let Ok(n) = timeout(ATTEMPT_TIMEOUT, socket.recv(&mut buf)).await
            && buf[..n?] == probe
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_an_echo_counts() {
        for (name, answer, want) in [
            ("echo", (|p| Some(p)) as fn(Vec<u8>) -> Option<Vec<u8>>, true),
            (
                "something else",
                |mut p| {
                    p[11] ^= 1;
                    Some(p)
                },
                false,
            ),
            ("silence", |_| None, false),
        ] {
            let responder = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let addr = responder.local_addr().unwrap();
            let respond = async {
                let mut buf = [0; 64];
                loop {
                    let (n, from) = responder.recv_from(&mut buf).await.unwrap();
                    assert!(n == 12 && buf.starts_with(b"ATLP"));
                    if let Some(answer) = answer(buf[..n].to_vec()) {
                        responder.send_to(&answer, from).await.unwrap();
                    }
                }
            };
            let got = tokio::select! { got = answers(addr) => got.unwrap(), () = respond => unreachable!() };
            assert_eq!(got, want, "{name}");
        }
    }
}
