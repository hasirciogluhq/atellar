//! Envelope encryption with AES-256-GCM: every value gets its own data key,
//! sealed with a secret key of the Hub. A sealed value is `atl1`, the ID of the
//! secret key (4 bytes), the length of the sealed data key (1 byte), the sealed
//! data key and the sealed value; both start with their nonce.

use std::collections::HashMap;

use anyhow::{Context, Result, anyhow, ensure};
use atellar_api::v1;
use atellar_store::{ListOptions, Object};
use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use sha2::{Digest, Sha256};

use crate::Hub;

const MAGIC: &[u8] = b"atl1";

/// The secret keys with their IDs.
pub(crate) struct Crypt(Vec<(KeyId, RandomizedNonceKey)>);

type KeyId = [u8; 4];

impl Crypt {
    pub fn new(keys: &[Vec<u8>]) -> Result<Self> {
        ensure!(!keys.is_empty(), "a secret key is required");
        let keys = keys.iter().map(|key| {
            ensure!(key.len() == 32, "secret keys must be 32 bytes, got {}", key.len());
            Ok((Sha256::digest(key)[..4].try_into()?, cipher(key)))
        });
        Ok(Self(keys.collect::<Result<_>>()?))
    }

    /// Seals with the first key.
    pub fn seal(&self, plain: &[u8]) -> Vec<u8> {
        let (id, key) = &self.0[0];
        let data_key: [u8; 32] = rand::random();
        let sealed_key = seal(key, &data_key);
        let len = [sealed_key.len() as u8];
        [MAGIC, id, &len, &sealed_key, &seal(&cipher(&data_key), plain)].concat()
    }

    pub fn open(&self, sealed: &[u8]) -> Result<Vec<u8>> {
        let (id, rest) = key_id(sealed).context("not a sealed value")?;
        let (len, rest) = rest.split_first().context("not a sealed value")?;
        let (sealed_key, value) = rest.split_at_checked((*len).into()).context("sealed value too short")?;
        let (_, key) = self.0.iter().find(|(k, _)| k == id).context("sealed with an unknown secret key")?;
        let data_key = open(key, sealed_key)?;
        ensure!(data_key.len() == 32, "sealed with a broken data key");
        open(&cipher(&data_key), value)
    }

    /// Whether a value is sealed with the first key.
    fn is_current(&self, sealed: &[u8]) -> bool {
        key_id(sealed).is_some_and(|(id, _)| *id == self.0[0].0)
    }

    pub fn seal_secret(&self, secret: &mut v1::Secret) {
        for value in secret.data.values_mut() {
            *value = self.seal(value);
        }
    }

    /// Leaves out values that fail to open rather than showing them sealed.
    pub fn open_secret(&self, secret: &mut v1::Secret) {
        let meta = &secret.meta;
        secret.data.retain(|key, value| match self.open(value) {
            Ok(plain) => {
                *value = plain;
                true
            }
            Err(e) => {
                tracing::error!(namespace = meta.namespace, name = meta.name, key, "open secret: {e:#}");
                false
            }
        });
    }
}

fn key_id(sealed: &[u8]) -> Option<(&KeyId, &[u8])> {
    sealed.strip_prefix(MAGIC)?.split_first_chunk()
}

fn cipher(key: &[u8]) -> RandomizedNonceKey {
    RandomizedNonceKey::new(&AES_256_GCM, key).expect("the key has 32 bytes")
}

fn seal(key: &RandomizedNonceKey, plain: &[u8]) -> Vec<u8> {
    let mut sealed = plain.to_vec();
    let nonce = key.seal_in_place_append_tag(Aad::empty(), &mut sealed).expect("the value is short enough to seal");
    [nonce.as_ref().as_slice(), &sealed].concat()
}

fn open(key: &RandomizedNonceKey, sealed: &[u8]) -> Result<Vec<u8>> {
    let (nonce, sealed) = sealed.split_first_chunk::<NONCE_LEN>().context("sealed value too short")?;
    let mut value = sealed.to_vec();
    let plain = key
        .open_in_place(Nonce::assume_unique_for_key(*nonce), Aad::empty(), &mut value)
        .map_err(|_| anyhow!("the value was changed or sealed with another key"))?;
    Ok(plain.to_vec())
}

impl Hub {
    /// Seals everything under an older secret key again after a rotation, so
    /// that key can be dropped.
    pub(crate) async fn reencrypt(&self) -> Result<()> {
        if self.crypt.0.len() == 1 {
            return Ok(());
        }
        for prefix in ["pki/ca.key", "clusterkey/"] {
            for (name, sealed) in self.store.list_keys(prefix).await? {
                if !self.crypt.is_current(&sealed) {
                    let plain = self.crypt.open(&sealed).with_context(|| name.clone())?;
                    self.store.set_key(&name, &self.crypt.seal(&plain), None).await?;
                }
            }
        }
        self.reencrypt_values(|s: &mut v1::Secret| {
            let history = s.history.iter_mut().flat_map(|r| r.data.values_mut());
            s.data.values_mut().chain(history).collect()
        })
        .await?;
        self.reencrypt_values(|o: &mut v1::CustomObject| o.random.values_mut().collect()).await
    }

    async fn reencrypt_values<T: Object>(&self, values: fn(&mut T) -> Vec<&mut Vec<u8>>) -> Result<()> {
        for object in self.table::<T>().list(&ListOptions::default()).await? {
            let mut result = Ok(());
            let changed = self.change(object.meta(), |o: &mut T| {
                let mut changed = false;
                // Equal values stay equal, so that no version seems changed.
                let mut resealed = HashMap::new();
                for value in values(o).into_iter().filter(|v| !self.crypt.is_current(v)) {
                    let new = match resealed.get(value) {
                        Some(new) => Vec::clone(new),
                        None => match self.crypt.open(value) {
                            Ok(plain) => self.crypt.seal(&plain),
                            Err(e) => {
                                let meta = object.meta();
                                let kind = T::KIND.table();
                                result = Err(e.context(format!("{kind} {}/{}", meta.namespace, meta.name)));
                                return false;
                            }
                        },
                    };
                    resealed.insert(std::mem::replace(value, new.clone()), new);
                    changed = true;
                }
                changed
            });
            changed.await?;
            result?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use base64::prelude::BASE64_STANDARD;

    use super::*;

    #[test]
    fn rotation() {
        let (old_key, new_key) = (vec![1; 32], vec![2; 32]);
        let sealed = Crypt::new(std::slice::from_ref(&old_key)).unwrap().seal(b"hello");
        let rotated = Crypt::new(&[new_key.clone(), old_key]).unwrap();
        assert_eq!(rotated.open(&sealed).unwrap(), b"hello");
        assert!(!rotated.is_current(&sealed));
        assert!(rotated.is_current(&rotated.seal(b"x")));
        assert!(Crypt::new(&[new_key]).unwrap().open(&sealed).is_err(), "sealed with a dropped key");
        assert!(Crypt::new(&[b"short".into()]).is_err());
        assert!(Crypt::new(&[]).is_err());
    }

    #[test]
    fn broken_values() {
        let crypt = Crypt::new(&[vec![7; 32]]).unwrap();
        let sealed = crypt.seal(b"hello");
        for i in 0..sealed.len() {
            let mut changed = sealed.clone();
            changed[i] ^= 1;
            assert!(crypt.open(&changed).is_err(), "byte {i} changed");
            assert!(crypt.open(&sealed[..i]).is_err(), "cut to {i} bytes");
        }
    }

    #[test]
    fn opens_what_the_go_hub_sealed() {
        let sealed = "YXRsMUuwb448R2wAq67w2/g3uFsnTcPNp/AmNQ3aEAW6fE0h6YSxfL/TsY9o3T0DAn5GdrX7LHz7X+Bd3HWiUXLnwpfe+00r\
                      +n5W6Ceet3kgOPt5D2Kn7cen/5i7gHyCalqwOVHLnrs=";
        let crypt = Crypt::new(&[vec![7; 32]]).unwrap();
        assert_eq!(crypt.open(&BASE64_STANDARD.decode(sealed).unwrap()).unwrap(), b"from go");
    }
}
