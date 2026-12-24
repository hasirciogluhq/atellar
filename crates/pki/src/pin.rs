use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, RootCertStore, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::SERVER_NAME;
use crate::ca::cert_pem_of;
use crate::tls::provider;

const PREFIX: &str = "sha256:";
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// The pin of a CA: the SHA-256 of its DER encoded public key, written as
/// `sha256:` and 64 hex characters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaHash([u8; 32]);

impl CaHash {
    pub(crate) fn of(cert: &CertificateDer<'_>) -> Result<Self> {
        let (_, cert) = x509_parser::parse_x509_certificate(cert)?;
        Ok(Self(Sha256::digest(cert.public_key().raw).into()))
    }

    /// The CA with this hash in a certificate chain, after the leaf.
    fn find<'a, 'b>(&self, chain: &'a [CertificateDer<'b>]) -> Option<&'a CertificateDer<'b>> {
        chain.iter().find(|cert| {
            x509_parser::parse_x509_certificate(cert).is_ok_and(|(_, c)| c.is_ca())
                && Self::of(cert).is_ok_and(|hash| hash == *self)
        })
    }
}

impl fmt::Display for CaHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{PREFIX}{}", hex::encode(self.0))
    }
}

impl FromStr for CaHash {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let Some(digits) = s.strip_prefix(PREFIX) else { bail!("CA hash must start with {PREFIX:?}") };
        let mut hash = [0; 32];
        hex::decode_to_slice(digits, &mut hash).context("CA hash must be sha256: followed by 64 hex characters")?;
        Ok(Self(hash))
    }
}

/// Connects to `addr` (`host:port`), finds the CA in the chain the server
/// presents, checks it against the pin and that it signed the server
/// certificate for [`SERVER_NAME`], and returns it as PEM. This is the only
/// connection made without a trusted CA, and the pin makes it safe.
pub async fn fetch_ca(addr: &str, pin: CaHash) -> Result<String> {
    let config = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinVerifier { pin, provider: provider() }))
        .with_no_client_auth();
    let fetch = async {
        let tcp = TcpStream::connect(addr).await?;
        let tls = TlsConnector::from(Arc::new(config)).connect(ServerName::try_from(SERVER_NAME)?, tcp).await?;
        let chain = tls.get_ref().1.peer_certificates().unwrap_or_default();
        pin.find(chain).map(cert_pem_of).context("server CA does not match the pinned hash")
    };
    tokio::time::timeout(FETCH_TIMEOUT, fetch)
        .await
        .context("timed out")
        .flatten()
        .with_context(|| format!("fetch CA from {addr}"))
}

/// Trusts the CA with the pinned hash, taken from the server's own chain.
#[derive(Debug)]
struct PinVerifier {
    pin: CaHash,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let Some(ca) = self.pin.find(intermediates) else {
            return Err(rustls::Error::General("server CA does not match the pinned hash".into()));
        };
        let mut roots = RootCertStore::empty();
        roots.add(ca.clone().into_owned())?;
        WebPkiServerVerifier::builder_with_provider(Arc::new(roots), self.provider.clone())
            .build()
            .map_err(|_| CertificateError::UnknownIssuer)?
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;
    use tokio_util::task::AbortOnDropHandle;

    use super::*;
    use crate::testing::Pki;
    use crate::{Identity, KeyPair, Kind};

    #[test]
    fn hash_format() {
        for (hash, ok) in [
            (format!("sha256:{}", "a".repeat(64)), true),
            (format!("sha256:{}", "A".repeat(64)), true),
            (format!("sha256:{}", "a".repeat(63)), false),
            ("a".repeat(64), false),
            (format!("sha256:{}", "z".repeat(64)), false),
        ] {
            let parsed = hash.parse::<CaHash>();
            assert_eq!(parsed.is_ok(), ok, "{hash}");
            if let Ok(parsed) = parsed {
                assert_eq!(parsed.to_string(), hash.to_lowercase());
            }
        }
    }

    #[tokio::test]
    async fn fetches_only_the_pinned_ca() {
        let (pki, other) = (Pki::default(), Pki::default());
        let hub = Identity::new(Kind::Hub, "", "hub");
        let foreign_leaf = KeyPair::new(&other.issue(&hub), pki.ca.pem()).unwrap();
        for (name, key_pair, pin, ok) in [
            ("pinned", pki.key_pair(&hub), pki.ca.hash(), true),
            ("wrong pin", pki.key_pair(&hub), other.ca.hash(), false),
            ("pinned CA did not sign the certificate", foreign_leaf, pki.ca.hash(), false),
            ("not a Hub or Manager", pki.key_pair(&Identity::new(Kind::Node, "eu", "n1")), pki.ca.hash(), false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let _server = AbortOnDropHandle::new(tokio::spawn(async move {
                crate::serve(listener, axum::Router::new(), &key_pair, CancellationToken::new()).await
            }));
            let got = fetch_ca(&addr, pin).await;
            assert_eq!(got.as_deref().ok(), ok.then_some(pki.ca.pem()), "{name}: {got:?}");
        }
    }
}
