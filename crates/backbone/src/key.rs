use std::str::FromStr;

use anyhow::{Context, Result};
use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use x25519_dalek::{PublicKey, StaticSecret};

/// A WireGuard private key. Keys are written in base64, like `wg` does.
#[derive(Clone)]
pub struct PrivateKey(StaticSecret);

impl PrivateKey {
    pub fn generate() -> Self {
        let mut bytes: [u8; 32] = rand::random();
        // Clamped like the kernel stores it, as `wg genkey` does.
        bytes[0] &= 248;
        bytes[31] = bytes[31] & 127 | 64;
        Self(bytes.into())
    }

    pub fn public_key(&self) -> String {
        encode(&self.public())
    }

    /// The key itself, to be stored.
    pub fn to_base64(&self) -> String {
        encode(&self.bytes())
    }

    pub(crate) fn public(&self) -> [u8; 32] {
        PublicKey::from(&self.0).to_bytes()
    }

    pub(crate) fn bytes(&self) -> [u8; 32] {
        self.0.to_bytes()
    }
}

impl FromStr for PrivateKey {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Ok(Self(parse(s)?.into()))
    }
}

pub(crate) fn encode(key: &[u8; 32]) -> String {
    BASE64_STANDARD.encode(key)
}

pub(crate) fn parse(s: &str) -> Result<[u8; 32]> {
    let key = BASE64_STANDARD.decode(s).ok().and_then(|bytes| bytes.try_into().ok());
    key.context("a WireGuard key is 32 bytes in base64")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        // From `wg genkey` and `wg pubkey`.
        let known: PrivateKey = "mM5MVyJ1c6vnLpK4nH+Sa4+NuliqaLGJuBrPGQYW6lQ=".parse().unwrap();
        assert_eq!(known.public_key(), "m0c4eTL1psRvG6vfnnjAvxMf/QQqVVEa84V6UVUGjmw=");
        let key = PrivateKey::generate();
        let again: PrivateKey = key.to_base64().parse().unwrap();
        assert_eq!(again.public_key(), key.public_key());
        for bad in ["", "x", "AAAA"] {
            assert!(bad.parse::<PrivateKey>().is_err(), "{bad:?}");
        }
    }
}
