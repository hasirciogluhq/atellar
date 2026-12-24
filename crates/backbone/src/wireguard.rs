//! The WireGuard device over generic netlink.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use genetlink::GenetlinkHandle;
use netlink_packet_core::{NLM_F_ACK, NLM_F_DUMP, NLM_F_DUMP_INTR, NLM_F_REQUEST, NetlinkMessage, NetlinkPayload};
use netlink_packet_generic::GenlMessage;
use netlink_packet_wireguard::{
    WireguardAddressFamily, WireguardAllowedIp, WireguardAllowedIpAttr, WireguardAttribute, WireguardCmd,
    WireguardMessage, WireguardPeer, WireguardPeerAttribute, WireguardPeerFlags,
};

use crate::PrivateKey;
use crate::peer::{Path, Peer};

/// Seconds; keeps NAT mappings open.
const KEEPALIVE: u16 = 25;
/// Peers per message, far below the 64 KiB an attribute can hold.
const BATCH: usize = 256;
/// How often a listing starts over when the peers change meanwhile.
const DUMP_ATTEMPTS: usize = 10;

pub struct Wireguard {
    handle: GenetlinkHandle,
    device: &'static str,
}

/// The kernel's view of the device.
#[derive(Default)]
pub struct Device {
    pub public_key: Option<[u8; 32]>,
    pub port: u16,
    pub peers: Vec<DevicePeer>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DevicePeer {
    pub key: [u8; 32],
    /// The Manager's, or where the peer's last authenticated packet came from.
    pub endpoint: Option<SocketAddr>,
    pub keepalive: u16,
    pub allowed_ips: Vec<(IpAddr, u8)>,
}

/// What to change about a peer; `None` leaves an attribute as it is.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Change {
    pub key: [u8; 32],
    pub remove: bool,
    /// The backbone IP, as the only allowed one.
    pub allowed_ip: Option<Ipv4Addr>,
    pub keepalive: Option<u16>,
    pub endpoint: Option<SocketAddr>,
}

impl Wireguard {
    /// Opens a socket in the network namespace of the calling thread. Requests
    /// complete while the returned connection is polled.
    pub fn connect(device: &'static str) -> Result<(impl Future<Output = ()> + Send + 'static, Self)> {
        let (connection, handle, _) = genetlink::new_connection().context("generic netlink")?;
        Ok((connection, Self { handle, device }))
    }

    pub async fn device(&self) -> Result<Device> {
        let mut device = Device::default();
        for attribute in self.dump().await.with_context(|| format!("read {}", self.device))? {
            match attribute {
                WireguardAttribute::PublicKey(key) => device.public_key = Some(key),
                WireguardAttribute::ListenPort(port) => device.port = port,
                WireguardAttribute::Peers(peers) => {
                    for peer in peers.into_iter().map(DevicePeer::from) {
                        // A peer that does not fit a message continues in the next one.
                        match device.peers.last_mut() {
                            Some(last) if last.key == peer.key => last.allowed_ips.extend(peer.allowed_ips),
                            _ => device.peers.push(peer),
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(device)
    }

    /// The device's attributes. A listing the kernel marks as interrupted may
    /// lack peers, so it starts over.
    pub async fn dump(&self) -> Result<Vec<WireguardAttribute>> {
        for _ in 0..DUMP_ATTEMPTS {
            let mut attributes = Vec::new();
            let mut interrupted = false;
            for (message, flags) in self.request(WireguardCmd::GetDevice, NLM_F_DUMP, Vec::new()).await? {
                interrupted |= flags & NLM_F_DUMP_INTR != 0;
                attributes.extend(message.attributes);
            }
            if interrupted {
                continue;
            }
            return Ok(attributes);
        }
        bail!("listing interrupted {DUMP_ATTEMPTS} times")
    }

    /// Setting the private key ends every session.
    pub async fn configure(&self, key: &PrivateKey, port: u16) -> Result<()> {
        self.set(vec![WireguardAttribute::PrivateKey(key.bytes()), WireguardAttribute::ListenPort(port)]).await
    }

    pub async fn change_peers(&self, changes: Vec<Change>) -> Result<()> {
        for batch in changes.chunks(BATCH) {
            self.set(vec![WireguardAttribute::Peers(batch.iter().map(WireguardPeer::from).collect())]).await?;
        }
        Ok(())
    }

    async fn set(&self, attributes: Vec<WireguardAttribute>) -> Result<()> {
        let result = self.request(WireguardCmd::SetDevice, NLM_F_ACK, attributes).await;
        result.with_context(|| format!("configure {}", self.device))?;
        Ok(())
    }

    /// Sends a request about the device and returns the replies with their
    /// netlink flags.
    async fn request(
        &self,
        cmd: WireguardCmd,
        flags: u16,
        mut attributes: Vec<WireguardAttribute>,
    ) -> Result<Vec<(WireguardMessage, u16)>> {
        attributes.insert(0, WireguardAttribute::IfName(self.device.into()));
        let mut request = NetlinkMessage::from(GenlMessage::from_payload(WireguardMessage { cmd, attributes }));
        request.header.flags = NLM_F_REQUEST | flags;
        let mut handle = self.handle.clone();
        let mut replies = handle.request(request).await?;
        let mut out = Vec::new();
        while let Some(reply) = replies.next().await {
            let reply = reply?;
            match reply.payload {
                NetlinkPayload::InnerMessage(message) => out.push((message.payload, reply.header.flags)),
                NetlinkPayload::Error(e) if e.code.is_some() => return Err(e.to_io().into()),
                _ => {}
            }
        }
        Ok(out)
    }
}

impl From<WireguardPeer> for DevicePeer {
    fn from(peer: WireguardPeer) -> Self {
        let mut out = Self::default();
        for attribute in peer.0 {
            match attribute {
                WireguardPeerAttribute::PublicKey(key) => out.key = key,
                WireguardPeerAttribute::Endpoint(endpoint) => out.endpoint = Some(endpoint),
                WireguardPeerAttribute::PersistentKeepalive(seconds) => out.keepalive = seconds,
                WireguardPeerAttribute::AllowedIps(ips) => out.allowed_ips.extend(ips.iter().filter_map(prefix)),
                _ => {}
            }
        }
        out
    }
}

fn prefix(allowed: &WireguardAllowedIp) -> Option<(IpAddr, u8)> {
    let ip = allowed.iter().find_map(|a| if let WireguardAllowedIpAttr::IpAddr(ip) = a { Some(*ip) } else { None })?;
    let bits =
        allowed.iter().find_map(|a| if let WireguardAllowedIpAttr::Cidr(bits) = a { Some(*bits) } else { None })?;
    Some((ip, bits))
}

impl From<&Change> for WireguardPeer {
    fn from(change: &Change) -> Self {
        let mut out = vec![WireguardPeerAttribute::PublicKey(change.key)];
        if change.remove {
            out.push(WireguardPeerAttribute::Flags(WireguardPeerFlags::RemoveMe));
        }
        out.extend(change.endpoint.map(WireguardPeerAttribute::Endpoint));
        out.extend(change.keepalive.map(WireguardPeerAttribute::PersistentKeepalive));
        if let Some(ip) = change.allowed_ip {
            out.push(WireguardPeerAttribute::Flags(WireguardPeerFlags::ReplaceAllowedIps));
            out.push(WireguardPeerAttribute::AllowedIps(vec![WireguardAllowedIp(vec![
                WireguardAllowedIpAttr::Family(WireguardAddressFamily::Ipv4),
                WireguardAllowedIpAttr::IpAddr(ip.into()),
                WireguardAllowedIpAttr::Cidr(32),
            ])]));
        }
        Self(out)
    }
}

/// The changes that turn the device's peers into `wanted`. An endpoint is only
/// set when it is new or the Manager changed it since `previous`: WireGuard
/// roams to the source of authenticated packets, and setting the same endpoint
/// again would undo a NAT rebinding it followed.
pub fn changes(wanted: &[Peer], device: &[DevicePeer], previous: &[Peer]) -> Vec<Change> {
    let configured = |peer: &Peer| match peer.path {
        Path::Wireguard { key, endpoint, .. } => Some((key, endpoint?)),
        Path::Underlay { .. } => None,
    };
    let previous: HashMap<_, _> = previous.iter().filter_map(configured).collect();
    let current: HashMap<_, _> = device.iter().map(|p| (p.key, p)).collect();
    let mut out = Vec::new();
    for peer in wanted {
        let Path::Wireguard { key, endpoint, keepalive, .. } = peer.path else { continue };
        let current = current.get(&key);
        let keepalive = if keepalive { KEEPALIVE } else { 0 };
        let change = Change {
            key,
            remove: false,
            allowed_ip: Some(peer.ip).filter(|ip| current.is_none_or(|c| c.allowed_ips != [(IpAddr::V4(*ip), 32)])),
            keepalive: Some(keepalive).filter(|k| current.is_none_or(|c| c.keepalive != *k)),
            endpoint: endpoint
                .filter(|e| current.is_none_or(|c| previous.get(&key) != Some(e) && c.endpoint != Some(*e))),
        };
        if change != (Change { key, ..Default::default() }) {
            out.push(change);
        }
    }
    let gone = device.iter().filter(|p| !wanted.iter().any(|w| w.key() == Some(&p.key)));
    out.extend(gone.map(|p| Change { key: p.key, remove: true, ..Default::default() }));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_changes() {
        const IP: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 2);
        let (k1, k2) = ([1; 32], [2; 32]);
        let endpoint: Option<SocketAddr> = "1.2.3.4:51820".parse().ok();
        let roamed: Option<SocketAddr> = "1.2.3.4:40000".parse().ok();
        let peer = |path| Peer { node: "n".into(), ip: IP, path, candidates: vec![] };
        let wanted = |key, endpoint, keepalive| peer(Path::Wireguard { key, endpoint, keepalive, direct: true });
        let device =
            |key, endpoint, keepalive| DevicePeer { key, endpoint, keepalive, allowed_ips: vec![(IP.into(), 32)] };
        let change = |key| Change { key, ..Default::default() };
        let remove = |key| Change { remove: true, ..change(key) };
        let new = |key, endpoint, keepalive| Change {
            allowed_ip: Some(IP),
            keepalive: Some(keepalive),
            endpoint,
            ..change(key)
        };
        let up = wanted(k1, endpoint, true);
        for (name, wanted, device, previous, want) in [
            ("new", vec![up.clone()], vec![], vec![], vec![new(k1, endpoint, 25)]),
            ("new without endpoint", vec![wanted(k1, None, false)], vec![], vec![], vec![new(k1, None, 0)]),
            ("unchanged", vec![up.clone()], vec![device(k1, endpoint, 25)], vec![up.clone()], vec![]),
            ("roamed stays", vec![up.clone()], vec![device(k1, roamed, 25)], vec![up.clone()], vec![]),
            (
                "endpoint changed by the Manager",
                vec![wanted(k1, roamed, true)],
                vec![device(k1, endpoint, 25)],
                vec![up.clone()],
                vec![Change { endpoint: roamed, ..change(k1) }],
            ),
            (
                "restart with another endpoint",
                vec![up.clone()],
                vec![device(k1, roamed, 25)],
                vec![],
                vec![Change { endpoint, ..change(k1) }],
            ),
            ("restart unchanged", vec![up.clone()], vec![device(k1, endpoint, 25)], vec![], vec![]),
            ("learned endpoint kept", vec![wanted(k1, None, true)], vec![device(k1, roamed, 25)], vec![], vec![]),
            (
                "keepalive off",
                vec![wanted(k1, endpoint, false)],
                vec![device(k1, endpoint, 25)],
                vec![up.clone()],
                vec![Change { keepalive: Some(0), ..change(k1) }],
            ),
            (
                "allowed IPs fixed",
                vec![up.clone()],
                vec![DevicePeer { allowed_ips: vec![], ..device(k1, endpoint, 25) }],
                vec![],
                vec![Change { allowed_ip: Some(IP), ..change(k1) }],
            ),
            ("removed", vec![], vec![device(k1, endpoint, 0)], vec![], vec![remove(k1)]),
            ("removed and back", vec![up.clone()], vec![], vec![up.clone()], vec![new(k1, endpoint, 25)]),
            (
                "key rotated",
                vec![wanted(k2, endpoint, false)],
                vec![device(k1, endpoint, 0)],
                vec![],
                vec![new(k2, endpoint, 0), remove(k1)],
            ),
            (
                "switched to the underlay",
                vec![peer(Path::Underlay { via: Ipv4Addr::LOCALHOST })],
                vec![device(k1, endpoint, 0)],
                vec![wanted(k1, endpoint, false)],
                vec![remove(k1)],
            ),
        ] {
            assert_eq!(changes(&wanted, &device, &previous), want, "{name}");
        }
    }
}
