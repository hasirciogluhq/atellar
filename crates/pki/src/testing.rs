//! A throwaway PKI for tests.

use std::time::SystemTime;

use crate::{Ca, Identity, Issued, KeyPair};

/// A fresh CA.
pub struct Pki {
    pub ca: Ca,
}

impl Default for Pki {
    fn default() -> Self {
        Self { ca: Ca::create(SystemTime::now()).unwrap().0 }
    }
}

impl Pki {
    pub fn issue(&self, id: &Identity) -> Issued {
        self.ca.issue(id, SystemTime::now()).unwrap()
    }

    /// A new certificate for `id`, served with the CA.
    pub fn key_pair(&self, id: &Identity) -> KeyPair {
        KeyPair::new(&self.issue(id), self.ca.pem()).unwrap()
    }
}
