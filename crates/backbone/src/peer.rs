use std::net::{Ipv4Addr, SocketAddr};

use anyhow::{Context, Result, bail};
use atellar_api::v1;

use crate::key;

/// A validated [`v1::Peer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    pub node: String,
    /// Its backbone IP.
    pub ip: Ipv4Addr,
    pub path: Path,
    /// Its addresses on underlay networks that may reach this node.
    pub candidates: Vec<SocketAddr>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Path {
    /// Unencrypted over a trusted segment.
    Underlay { via: Ipv4Addr },
    Wireguard {
        key: [u8; 32],
        /// `None` when it is learned from the peer's handshakes.
        endpoint: Option<SocketAddr>,
        keepalive: bool,
        /// To a public or hole-punched endpoint.
        direct: bool,
    },
}

impl Peer {
    pub fn parse(peer: &v1::Peer) -> Result<Self> {
        let path = match peer.path_type.as_known() {
            Some(v1::PathType::Underlay) => Path::Underlay { via: peer.endpoint.parse().context("next hop")? },
            Some(
                path @ (v1::PathType::WireguardUnderlay | v1::PathType::WireguardDirect | v1::PathType::WireguardRelay),
            ) => Path::Wireguard {
                key: key::parse(&peer.public_key)?,
                endpoint: match peer.endpoint.as_str() {
                    "" => None,
                    endpoint => Some(endpoint.parse().context("endpoint")?),
                },
                keepalive: peer.keepalive,
                direct: path == v1::PathType::WireguardDirect,
            },
            _ => bail!("unknown path type {:?}", peer.path_type),
        };
        Ok(Self {
            node: peer.node.clone(),
            ip: peer.backbone_ip.parse().context("backbone IP")?,
            path,
            candidates: peer.candidates.iter().map(|c| c.parse()).collect::<Result<_, _>>().context("candidate")?,
        })
    }

    /// The WireGuard public key, unless the peer is reached over the underlay.
    pub fn key(&self) -> Option<&[u8; 32]> {
        match &self.path {
            Path::Wireguard { key, .. } => Some(key),
            Path::Underlay { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses() {
        let key = [7; 32];
        let base = v1::Peer {
            node: "n".into(),
            backbone_ip: "100.64.0.2".into(),
            public_key: key::encode(&key),
            path_type: v1::PathType::WireguardDirect.into(),
            ..Default::default()
        };
        let peer = |path, candidates: &[&str]| Peer {
            node: "n".into(),
            ip: Ipv4Addr::new(100, 64, 0, 2),
            path,
            candidates: candidates.iter().map(|c| c.parse().unwrap()).collect(),
        };
        for (name, peer, want) in [
            (
                "wireguard",
                v1::Peer {
                    endpoint: "1.2.3.4:51820".into(),
                    candidates: vec!["10.0.0.2:7474".into()],
                    keepalive: true,
                    ..base.clone()
                },
                Some(peer(
                    Path::Wireguard {
                        key,
                        endpoint: Some("1.2.3.4:51820".parse().unwrap()),
                        keepalive: true,
                        direct: true,
                    },
                    &["10.0.0.2:7474"],
                )),
            ),
            (
                "learned endpoint",
                v1::Peer { path_type: v1::PathType::WireguardRelay.into(), ..base.clone() },
                Some(peer(Path::Wireguard { key, endpoint: None, keepalive: false, direct: false }, &[])),
            ),
            (
                "underlay",
                v1::Peer {
                    path_type: v1::PathType::Underlay.into(),
                    public_key: String::new(),
                    endpoint: "10.0.0.2".into(),
                    ..base.clone()
                },
                Some(peer(Path::Underlay { via: Ipv4Addr::new(10, 0, 0, 2) }, &[])),
            ),
            ("underlay without next hop", v1::Peer { path_type: v1::PathType::Underlay.into(), ..base.clone() }, None),
            ("IPv6 backbone", v1::Peer { backbone_ip: "fd00::2".into(), ..base.clone() }, None),
            ("bad key", v1::Peer { public_key: "x".into(), ..base.clone() }, None),
            ("bad endpoint", v1::Peer { endpoint: "1.2.3.4".into(), ..base.clone() }, None),
            ("no path", v1::Peer { path_type: Default::default(), ..base.clone() }, None),
            ("bad candidate", v1::Peer { candidates: vec!["10.0.0.2".into()], ..base.clone() }, None),
        ] {
            let got = Peer::parse(&peer);
            assert_eq!(got.as_ref().ok(), want.as_ref(), "{name}: {got:?}");
        }
    }
}
