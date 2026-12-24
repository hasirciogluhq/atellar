use std::sync::Arc;

use anyhow::{Result, ensure};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use rustls::server::WebPkiClientVerifier;
use rustls::version::TLS13;
use rustls::{ClientConfig, RootCertStore, ServerConfig, SupportedProtocolVersion};

use crate::KeyPair;

/// AWS-LC, since *ring* has no post-quantum key exchange. It is named in every
/// configuration because rustls has no default with both compiled in.
pub(crate) fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// Serves `key_pair`. With `client_ca`, clients must present a certificate it
/// signed; read who they are with [`Identity::of`](crate::Identity::of).
pub fn server_config(key_pair: &KeyPair, client_ca: Option<&str>) -> Result<ServerConfig> {
    let builder =
        ServerConfig::builder_with_provider(provider()).with_protocol_versions(versions(client_ca.is_some()))?;
    let builder = match client_ca {
        None => builder.with_no_client_auth(),
        Some(ca) => builder.with_client_cert_verifier(
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots(ca)?), provider()).build()?,
        ),
    };
    let mut config = builder.with_cert_resolver(Arc::new(key_pair.clone()));
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}

/// Trusts only the CA and presents `key_pair`, if any. The caller names the
/// server to verify: [`SERVER_NAME`](crate::SERVER_NAME) for Hub and Manager,
/// the backbone IP for nodes.
pub fn client_config(ca_pem: &str, key_pair: Option<&KeyPair>) -> Result<ClientConfig> {
    let builder = ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(versions(key_pair.is_some()))?
        .with_root_certificates(roots(ca_pem)?);
    let mut config = match key_pair {
        None => builder.with_no_client_auth(),
        Some(key_pair) => builder.with_client_cert_resolver(Arc::new(key_pair.clone())),
    };
    config.alpn_protocols = vec![b"h2".to_vec()];
    Ok(config)
}

/// Mutual authentication requires TLS 1.3, which does not show the client
/// certificate to the network.
fn versions(mutual: bool) -> &'static [&'static SupportedProtocolVersion] {
    if mutual { const { &[&TLS13] } } else { rustls::ALL_VERSIONS }
}

fn roots(ca_pem: &str) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(ca_pem.as_bytes()) {
        roots.add(cert?)?;
    }
    ensure!(!roots.is_empty(), "no CA certificate found");
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use rustls::pki_types::ServerName;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    use super::*;
    use crate::testing::Pki;
    use crate::{Identity, Kind};

    #[tokio::test]
    async fn mutual_authentication() {
        let (pki, other) = (Pki::default(), Pki::default());
        let node = Identity::new(Kind::Node, "eu", "n1").with_sans(["127.0.0.1"]);
        let ingress = Identity::new(Kind::Workload, "eu", "ingress");
        let trusted = client_config(pki.ca.pem(), Some(&pki.key_pair(&ingress))).unwrap();
        for (name, client, server_name, want) in [
            ("trusted", trusted.clone(), "127.0.0.1", Some(&ingress)),
            ("other address", trusted, "127.0.0.2", None),
            (
                "foreign client",
                client_config(pki.ca.pem(), Some(&other.key_pair(&ingress))).unwrap(),
                "127.0.0.1",
                None,
            ),
            (
                "foreign server",
                client_config(other.ca.pem(), Some(&pki.key_pair(&ingress))).unwrap(),
                "127.0.0.1",
                None,
            ),
            ("no certificate", client_config(pki.ca.pem(), None).unwrap(), "127.0.0.1", None),
        ] {
            let server = server_config(&pki.key_pair(&node), Some(pki.ca.pem())).unwrap();
            let (a, b) = tokio::io::duplex(1 << 16);
            let connect = async {
                let name = ServerName::try_from(server_name).unwrap();
                let mut tls = TlsConnector::from(Arc::new(client)).connect(name, a).await?;
                tls.write_all(b"x").await?;
                tls.read_u8().await
            };
            let accept = async {
                let mut tls = TlsAcceptor::from(Arc::new(server)).accept(b).await.ok()?;
                let id = Identity::of(&tls.get_ref().1.peer_certificates()?[0]).unwrap();
                tls.read_u8().await.ok()?;
                tls.write_u8(b'y').await.ok()?;
                Some(id)
            };
            let (connected, seen) = tokio::join!(connect, accept);
            assert_eq!(connected.is_ok(), want.is_some(), "{name}: {connected:?}");
            assert_eq!(seen.as_ref(), want, "{name}");
        }
    }

    #[test]
    fn requires_a_ca() {
        assert!(client_config("", None).is_err());
    }
}
