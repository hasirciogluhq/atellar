use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use arc_swap::ArcSwap;
use rustls::SignatureScheme;
use rustls::client::ResolvesClientCert;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;

use crate::Issued;
use crate::ca::RENEW_BEFORE;
use crate::tls::provider;

/// How often a running renewal looks at the clock, which may jump.
const CHECK_EVERY: Duration = Duration::from_secs(3600);
/// The wait after an attempt to renew.
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// The replaceable certificate of a server or client. Clones share it, and
/// every TLS configuration made from it uses the current certificate for new
/// connections.
#[derive(Clone)]
pub struct KeyPair {
    ca: Arc<[CertificateDer<'static>]>,
    current: Arc<ArcSwap<Current>>,
}

struct Current {
    key: Arc<CertifiedKey>,
    not_after: SystemTime,
}

impl KeyPair {
    /// The CA is served after the certificate, so a client that only has its
    /// pin can check it.
    pub fn new(issued: &Issued, ca_pem: &str) -> Result<Self> {
        let ca = CertificateDer::pem_slice_iter(ca_pem.as_bytes()).collect::<Result<Arc<[_]>, _>>()?;
        let current = Current::load(issued, &ca)?;
        Ok(Self { ca, current: Arc::new(ArcSwap::from_pointee(current)) })
    }

    /// Replaces the certificate.
    pub fn set(&self, issued: &Issued) -> Result<()> {
        self.current.store(Arc::new(Current::load(issued, &self.ca)?));
        Ok(())
    }

    /// Replaces the certificate with what `renew` returns whenever it gets
    /// close to expiry, until dropped. When renewing fails the old certificate
    /// is kept, which is still valid for weeks, and `renew` is tried again.
    pub async fn keep_renewed<Fut>(&self, mut renew: impl FnMut() -> Fut) -> !
    where
        Fut: Future<Output = Result<Issued>>,
    {
        loop {
            let left = self.current.load().not_after.duration_since(SystemTime::now()).unwrap_or_default();
            if left > RENEW_BEFORE {
                tokio::time::sleep((left - RENEW_BEFORE).min(CHECK_EVERY)).await;
                continue;
            }
            match renew().await.and_then(|issued| self.set(&issued)) {
                Ok(()) => tracing::info!("certificate renewed"),
                Err(e) => tracing::warn!("renew certificate: {e:#}"),
            }
            tokio::time::sleep(RETRY_AFTER).await;
        }
    }
}

impl Current {
    fn load(issued: &Issued, ca: &[CertificateDer<'static>]) -> Result<Self> {
        let mut key = certified_key(&issued.cert_pem, &issued.key_pem)?;
        let (_, cert) = x509_parser::parse_x509_certificate(&key.cert[0])?;
        let not_after = UNIX_EPOCH + Duration::from_secs(cert.validity().not_after.timestamp().max(0) as u64);
        key.cert.extend_from_slice(ca);
        Ok(Self { key: Arc::new(key), not_after })
    }
}

/// A certificate chain and its private key (PKCS #8, SEC 1 or PKCS #1) from
/// PEM; fails when they do not belong together.
pub fn certified_key(cert_pem: &str, key_pem: &str) -> Result<CertifiedKey> {
    let chain = CertificateDer::pem_slice_iter(cert_pem.as_bytes()).collect::<Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).context("private key")?;
    let key = provider().key_provider.load_private_key(key)?;
    // `CertifiedKey::from_der` would refuse critical extensions that rustls does
    // not know, and certificates of ACME challenges have one.
    let (_, cert) = x509_parser::parse_x509_certificate(chain.first().context("no certificate")?)?;
    let public_key = key.public_key().context("private key without a public key")?;
    ensure!(cert.public_key().raw == &public_key[..], "the private key is not the certificate's");
    Ok(CertifiedKey::new(chain, key))
}

impl fmt::Debug for KeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("KeyPair")
    }
}

impl ResolvesServerCert for KeyPair {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.current.load().key.clone())
    }
}

impl ResolvesClientCert for KeyPair {
    fn resolve(&self, _: &[&[u8]], _: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        Some(self.current.load().key.clone())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::{Ca, Identity, Kind};

    const DAY: Duration = Duration::from_secs(24 * 3600);

    #[tokio::test(start_paused = true)]
    async fn renews_before_expiry() {
        let now = SystemTime::now();
        let ca = Ca::create(now).unwrap().0;
        let hub = Identity::new(Kind::Hub, "", "hub");
        let fresh = ca.issue(&hub, now).unwrap();
        for (name, issued, renewals) in
            [("due", now - 80 * DAY, 2), ("expired", now - 100 * DAY, 2), ("not due", now - 59 * DAY, 0)]
        {
            let pair = KeyPair::new(&ca.issue(&hub, issued).unwrap(), ca.pem()).unwrap();
            let old = pair.current.load().key.cert.clone();
            let calls = Cell::new(0);
            let renew = || {
                calls.set(calls.get() + 1);
                // The first attempt fails.
                let result = if calls.get() == 1 { Err(anyhow::anyhow!("down")) } else { Ok(fresh.clone()) };
                async { result }
            };
            let run = tokio::time::timeout(Duration::from_secs(3600), pair.keep_renewed(renew));
            assert!(run.await.is_err());
            assert_eq!(calls.get(), renewals, "{name}");
            let new = pair.current.load().key.cert.clone();
            assert_eq!(new.len(), 2, "{name}: the chain lost the CA");
            assert_eq!(new[0] != old[0], renewals > 0, "{name}");
        }
    }

    #[test]
    fn rejects_a_foreign_key() {
        let ca = Ca::create(SystemTime::now()).unwrap().0;
        let issue = || ca.issue(&Identity::new(Kind::Hub, "", "hub"), SystemTime::now()).unwrap();
        let (a, b) = (issue(), issue());
        assert!(certified_key(&a.cert_pem, &a.key_pem).is_ok());
        assert!(certified_key(&a.cert_pem, &b.key_pem).is_err());
        assert!(certified_key("", &a.key_pem).is_err());
        assert!(certified_key(&a.cert_pem, "").is_err());
    }
}
