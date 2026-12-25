//! The state of the ingress's ACME orders. It lives in the system namespace,
//! which the feeds carry to every Manager: a Config `acme-...` for each pending
//! challenge and a Secret `tls-...` for each host certificate. Both hold their
//! host under `host`; Managers recognize them by these name prefixes.
//!
//! A challenge Config may hold the key of a TLS-ALPN-01 challenge certificate
//! unsealed: the certificate is self-signed, lives for one authorization and
//! proves nothing by itself. The CA trusts only who answers on the host's
//! address.

use std::sync::Arc;
use std::time::Duration;

use atellar_api::enum_name;
use atellar_api::v1::{self, IngressProtocol};
use atellar_auth::SYSTEM_NAMESPACE;
use atellar_pki::certified_key;
use atellar_store::{Kind, ListOptions};
use connectrpc::ConnectError;
use rustls::client::verify_server_name;
use rustls::pki_types::ServerName;
use rustls::server::ParsedCertificate;
use sha2::{Digest, Sha256};

use crate::Hub;

type Result<T = (), E = ConnectError> = std::result::Result<T, E>;

const LEASE_TTL: Duration = Duration::from_secs(120);
const CHALLENGE_PREFIX: &str = "acme-";

fn challenge_name(token: &str) -> String {
    format!("{CHALLENGE_PREFIX}{}", hex::encode(&Sha256::digest(token)[..8]))
}

/// The readable host cut to fit a name, made unique by a hash of the full host
/// (`a-b.c` and `a.b-c` read the same).
pub(crate) fn certificate_name(host: &str) -> String {
    let readable: String = host.replace('.', "-").chars().take(46).collect();
    format!("tls-{}-{}", readable.trim_end_matches('-'), hex::encode(&Sha256::digest(host)[..4]))
}

fn meta(name: String) -> v1::Meta {
    v1::Meta { namespace: SYSTEM_NAMESPACE.to_owned(), name, ..Default::default() }
}

impl Hub {
    /// The HTTP Ingresses of a host whose certificate comes from ACME. Orders
    /// for other hosts are refused.
    async fn ingresses_of(&self, host: &str) -> Result<Vec<Arc<v1::Ingress>>> {
        let http = ListOptions::field("protocol", enum_name::<IngressProtocol>(IngressProtocol::Http.into()));
        let mut ingresses = self.table::<v1::Ingress>().list(&http).await?;
        ingresses.retain(|i| {
            let from_acme = i.is_built_in() && i.terminates_tls() && i.tls_secret.is_empty();
            from_acme && i.all_hosts().iter().any(|h| h == host)
        });
        if ingresses.is_empty() {
            return Err(ConnectError::failed_precondition(format!("no HTTP Ingress needs a certificate for {host}")));
        }
        Ok(ingresses)
    }

    /// Grants or renews the right of one ingress node to order the certificate
    /// of a host.
    pub(crate) async fn acme_lease(&self, cluster: &str, req: v1::AcquireAcmeLeaseRequest) -> Result<bool> {
        if req.node.is_empty() {
            return Err(ConnectError::invalid_argument("node is required"));
        }
        self.ingresses_of(&req.host).await?;
        let holder = format!("{cluster}/{}", req.node);
        Ok(self.store.acquire_lease(&format!("acme/{}", req.host), &holder, LEASE_TTL).await? == holder)
    }

    pub(crate) async fn store_challenge(&self, challenge: v1::AcmeChallenge) -> Result {
        let v1::AcmeChallenge { token, key_authorization, host, cert_pem, key_pem, .. } = challenge;
        if token.is_empty() || key_authorization.is_empty() {
            return Err(ConnectError::invalid_argument("token and key_authorization are required"));
        }
        self.ingresses_of(&host).await?;
        let meta = meta(challenge_name(&token)).into();
        let mut data = vec![("token", token), ("key_authorization", key_authorization), ("host", host)];
        if !cert_pem.is_empty() {
            data.extend([("cert.pem", cert_pem), ("key.pem", key_pem)]);
        }
        let data = data.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        Ok(self.ensure(v1::Config { meta, data, ..Default::default() }).await?)
    }

    pub(crate) async fn delete_challenge(&self, token: &str) -> Result {
        Ok(self.discard(Kind::Configs, SYSTEM_NAMESPACE, &challenge_name(token)).await?)
    }

    /// Stores the certificate of a host, marks its Ingresses ready and removes
    /// challenges an interrupted order of the host left behind.
    pub(crate) async fn store_certificate(&self, certificate: v1::Certificate) -> Result {
        let v1::Certificate { host, cert_pem, key_pem, .. } = certificate;
        let ingresses = self.ingresses_of(&host).await?;
        check_certificate(&host, &cert_pem, &key_pem)
            .map_err(|e| ConnectError::invalid_argument(format!("certificate: {e:#}")))?;
        let data = [("host", &host), ("cert.pem", &cert_pem), ("key.pem", &key_pem)];
        let mut secret = v1::Secret {
            meta: meta(certificate_name(&host)).into(),
            data: data.into_iter().map(|(k, v)| (k.to_owned(), v.clone().into_bytes())).collect(),
            ..Default::default()
        };
        self.crypt.seal_secret(&mut secret);
        self.ensure(secret).await?;
        self.refresh_certificates(&ingresses).await?;
        for config in self.table::<v1::Config>().list(&ListOptions::namespace(SYSTEM_NAMESPACE)).await? {
            if config.meta.name.starts_with(CHALLENGE_PREFIX) && config.data.get("host") == Some(&host) {
                self.discard(Kind::Configs, SYSTEM_NAMESPACE, &config.meta.name).await?;
            }
        }
        Ok(())
    }
}

/// Checks that the key belongs to the certificate and that it is for the host.
pub(crate) fn check_certificate(host: &str, cert_pem: &str, key_pem: &str) -> anyhow::Result<()> {
    let key = certified_key(cert_pem, key_pem)?;
    verify_server_name(&ParsedCertificate::try_from(&key.cert[0])?, &ServerName::try_from(host)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::valid_name;

    #[test]
    fn names() {
        let long = format!("{}.example.com", "a".repeat(60));
        for host in ["example.com", "a-b.c", "a.b-c", &long, &format!("{}io", "ab.".repeat(80))] {
            assert_eq!(valid_name(&certificate_name(host)), Ok(()), "{host}");
        }
        // Stored names must not change: an upgrade would order every certificate again.
        assert_eq!(certificate_name("example.com"), "tls-example-com-a379a6f6");
        assert_eq!(challenge_name("tok"), "acme-1a7674eb4ee78df7");
        assert_ne!(certificate_name("a-b.c"), certificate_name("a.b-c"));
        assert_eq!(valid_name(&challenge_name("Supmr7nOx0QClgvq-8IMaRznBiFxTWxZxL8ktzpZQV4")), Ok(()));
    }
}
