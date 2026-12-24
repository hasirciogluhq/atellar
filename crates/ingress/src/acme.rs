//! Certificates from ACME.
//!
//! ACME runs on one ingress instance per host: the holder of the host's lease
//! in the Hub. It keeps renewing the lease while the host needs a certificate,
//! through failed orders and their backoff too, so retries are paced for all
//! instances together. Another instance takes over only when the holder stops
//! renewing.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use arc_swap::ArcSwap;
use atellar_api::v1;
use atellar_api::v1::__buffa::oneof::workload_message::Msg;
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use instant_acme::{
    Account, AuthorizationStatus, Challenge, ChallengeType, Identifier, KeyAuthorization, NewAccount, NewOrder, Order,
    OrderStatus, RetryPolicy,
};
use rcgen::{CertificateParams, CustomExtension, DistinguishedName, KeyPair, PKCS_ECDSA_P256_SHA256};
use rustls::RootCertStore;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use tokio::sync::{OnceCell, watch};
use tokio::time::{Instant, interval, sleep, timeout};
use tokio_util::task::AbortOnDropHandle;

use crate::manager::Manager;
use crate::table::Table;

/// How often held leases are renewed and other hosts' leases asked for; the Hub
/// keeps a lease for 2 minutes.
pub const LEASE_RENEW: Duration = Duration::from_secs(20);
/// When a holder without a grant stops, well before the Hub hands the lease to
/// someone else.
const LEASE_LOST: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const ORDER_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Bounds the wait for a challenge to come back through the feed, which means
/// the Hub stored it for every cluster.
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(30);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);
const MIN_BACKOFF: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(3600);
/// How the server is asked for the outcome of a validation or an order.
const POLL: RetryPolicy = RetryPolicy::new().initial_delay(Duration::from_secs(1)).backoff(1.1).timeout(ORDER_TIMEOUT);

/// The ACME server and account to use.
#[derive(Clone, Debug)]
pub struct Config {
    /// URL of its directory.
    pub directory: String,
    /// Contact of the account, may be empty.
    pub email: String,
    /// PEM trusted for the server instead of the system roots, such as Pebble's
    /// in tests; empty for the system roots.
    pub ca_pem: Vec<u8>,
}

/// Obtains certificates for the hosts of the table.
pub struct Acme {
    issuer: Arc<Issuer>,
    /// The hosts whose lease this instance holds or held.
    hosts: HashMap<String, Host>,
}

struct Host {
    /// When the lease was granted last.
    granted: watch::Sender<Instant>,
    task: AbortOnDropHandle<()>,
}

struct Issuer {
    config: Config,
    roots: Option<RootCertStore>,
    /// This process's ACME account, registered with the first order. Its key is
    /// only in memory: the ingress keeps no state.
    account: OnceCell<Account>,
    manager: Arc<Manager>,
    table: Arc<ArcSwap<Table>>,
}

impl Acme {
    pub fn new(config: Config, manager: Arc<Manager>, table: Arc<ArcSwap<Table>>) -> Result<Self> {
        let mut roots = None;
        if !config.ca_pem.is_empty() {
            let store = roots.insert(RootCertStore::empty());
            for cert in CertificateDer::pem_slice_iter(&config.ca_pem) {
                store.add(cert.context("ACME CA")?)?;
            }
            ensure!(!store.is_empty(), "no certificate in the ACME CA PEM");
        }
        let issuer = Issuer { config, roots, account: OnceCell::new(), manager, table };
        Ok(Self { issuer: Arc::new(issuer), hosts: HashMap::new() })
    }

    /// Asks for the lease of every HTTP host that needs a certificate; for held
    /// leases this is the renewal.
    pub async fn request_leases(&self) {
        let (table, now) = (self.issuer.table.load_full(), SystemTime::now());
        let request = async {
            for host in table.hosts.keys().filter(|h| table.needs_certificate(h, now)) {
                self.issuer.manager.send(Msg::AcquireLease(host.clone())).await?;
            }
            anyhow::Ok(())
        };
        // While the stream is down the next round asks again.
        let _ = timeout(REQUEST_TIMEOUT, request).await;
    }

    /// Records a granted lease and starts working on the host.
    pub fn granted(&mut self, host: String) {
        self.hosts.retain(|_, h| !h.task.is_finished());
        if let Some(h) = self.hosts.get(&host) {
            h.granted.send_replace(Instant::now());
            return;
        }
        let granted = watch::Sender::new(Instant::now());
        let (issuer, name, lease) = (self.issuer.clone(), host.clone(), granted.subscribe());
        let task = AbortOnDropHandle::new(tokio::spawn(async move { issuer.own(&name, lease).await }));
        self.hosts.insert(host, Host { granted, task });
    }
}

impl Issuer {
    /// Obtains a certificate for `host` while holding its lease, and sends it
    /// until it comes back through the feed.
    async fn own(&self, host: &str, lease: watch::Receiver<Instant>) {
        let mut issued = None;
        let (mut attempt, mut backoff) = (0, MIN_BACKOFF);
        let held = || lease.borrow().elapsed() < LEASE_LOST;
        while held() && self.table.load().needs_certificate(host, SystemTime::now()) {
            let mut wait = LEASE_RENEW;
            if issued.is_none() {
                match self.obtain(host, attempt).await {
                    Ok(certificate) => {
                        tracing::info!(host, "ingress: certificate obtained");
                        issued = Some(certificate);
                    }
                    Err(e) => {
                        tracing::warn!(host, attempt, retry_in = ?backoff, "ingress: acme order: {e:#}");
                        attempt += 1;
                        wait = backoff;
                        backoff = (2 * backoff).min(MAX_BACKOFF);
                    }
                }
            }
            if let Some(certificate) = &issued
                && self.manager.send(certificate.clone()).await.is_err()
            {
                return;
            }
            sleep(wait).await;
        }
    }

    /// Runs one order for `host`. Its challenges are published to every ingress
    /// instance and removed when it ends.
    async fn obtain(&self, host: &str, attempt: usize) -> Result<v1::Certificate> {
        let mut tokens = Vec::new();
        let result = timeout(ORDER_TIMEOUT, self.order(host, attempt, &mut tokens)).await;
        let cleanup = async {
            for token in tokens {
                self.manager.send(Msg::DeleteAcmeChallenge(token)).await?;
            }
            anyhow::Ok(())
        };
        // A challenge that stays is only garbage.
        let _ = timeout(CLEANUP_TIMEOUT, cleanup).await;
        result.context("ACME order")?
    }

    async fn order(&self, host: &str, attempt: usize, tokens: &mut Vec<String>) -> Result<v1::Certificate> {
        let account = self.account.get_or_try_init(|| self.register()).await.context("register acme account")?;
        let mut order = account.new_order(&NewOrder::new(&[Identifier::Dns(host.to_owned())])).await?;
        let mut authorizations = order.authorizations();
        while let Some(authorization) = authorizations.next().await {
            let mut authorization = authorization?;
            if authorization.status == AuthorizationStatus::Valid {
                continue;
            }
            let ty = pick_challenge(&authorization.challenges, attempt)
                .with_context(|| format!("no http-01 or tls-alpn-01 challenge offered for {host}"))?;
            let mut challenge = authorization.challenge(ty.clone()).context("the challenge is gone")?;
            let token = challenge.token.clone();
            let published = publication(host, &ty, &token, &challenge.key_authorization())?;
            tokens.push(token.clone());
            self.manager.send(published).await?;
            timeout(PUBLISH_TIMEOUT, self.published(&token)).await.context("challenge not published")?;
            challenge.set_ready().await?;
        }
        if order.poll_ready(&POLL).await? == OrderStatus::Invalid {
            bail!("validation failed: {}", failures(&mut order).await);
        }
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
        let mut params = CertificateParams::new([host.to_owned()])?;
        params.distinguished_name = DistinguishedName::new();
        order.finalize_csr(params.serialize_request(&key)?.der()).await?;
        let cert_pem = order.poll_certificate(&POLL).await?;
        Ok(v1::Certificate { host: host.to_owned(), cert_pem, key_pem: key.serialize_pem(), ..Default::default() })
    }

    async fn register(&self) -> Result<Account> {
        let connector = HttpsConnectorBuilder::new();
        let connector = match &self.roots {
            Some(roots) => connector.with_tls_config(
                rustls::ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                    .with_safe_default_protocol_versions()?
                    .with_root_certificates(roots.clone())
                    .with_no_client_auth(),
            ),
            None => connector.with_provider_and_native_roots(aws_lc_rs::default_provider())?,
        };
        let connector = connector.https_only().enable_http1().enable_http2().build();
        let http = Box::new(Client::builder(TokioExecutor::new()).build(connector));
        let contact = format!("mailto:{}", self.config.email);
        let contact = if self.config.email.is_empty() { &[][..] } else { &[contact.as_str()] };
        let account = NewAccount { contact, terms_of_service_agreed: true, only_return_existing: false };
        let directory = self.config.directory.clone();
        Ok(Account::builder_with_http(http).create(&account, directory, None).await?.0)
    }

    /// Waits until a challenge comes back through the feed.
    async fn published(&self, token: &str) {
        let mut tick = interval(Duration::from_millis(100));
        while !self.table.load().tokens.contains_key(token) {
            tick.tick().await;
        }
    }
}

/// Prefers HTTP-01 and alternates with TLS-ALPN-01 on retries, so a host whose
/// port 80 is blocked still gets a certificate.
fn pick_challenge(offered: &[Challenge], attempt: usize) -> Option<ChallengeType> {
    let mut types = [ChallengeType::Http01, ChallengeType::TlsAlpn01];
    types.rotate_left(attempt % 2);
    types.into_iter().find(|ty| offered.iter().any(|c| c.r#type == *ty))
}

/// What every ingress instance needs to answer a challenge.
fn publication(
    host: &str,
    ty: &ChallengeType,
    token: &str,
    key_authorization: &KeyAuthorization,
) -> Result<v1::AcmeChallenge> {
    let mut challenge = v1::AcmeChallenge {
        token: token.to_owned(),
        key_authorization: key_authorization.as_str().to_owned(),
        host: host.to_owned(),
        ..Default::default()
    };
    if *ty == ChallengeType::TlsAlpn01 {
        (challenge.cert_pem, challenge.key_pem) = challenge_certificate(host, key_authorization.digest().as_ref())?;
    }
    Ok(challenge)
}

/// The self-signed certificate a TLS-ALPN-01 validator expects, and its key.
fn challenge_certificate(host: &str, digest: &[u8]) -> Result<(String, String)> {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let mut params = CertificateParams::new([host.to_owned()])?;
    params.custom_extensions = vec![CustomExtension::new_acme_identifier(digest)];
    Ok((params.self_signed(&key)?.pem(), key.serialize_pem()))
}

/// Why the validations of an order failed.
async fn failures(order: &mut Order) -> String {
    let mut out = Vec::new();
    let mut authorizations = order.authorizations();
    while let Some(Ok(mut authorization)) = authorizations.next().await {
        if let Ok(state) = authorization.refresh().await {
            out.extend(state.challenges.iter().filter_map(|c| c.error.as_ref()).map(ToString::to_string));
        }
    }
    out.join("; ")
}

#[cfg(test)]
mod tests {
    use x509_parser::extensions::GeneralName;

    use super::*;

    #[test]
    fn challenge_certificates_answer_the_validator() {
        let digest = [7; 32];
        let (cert_pem, key_pem) = challenge_certificate("a.example.com", &digest).unwrap();
        let certified = atellar_pki::certified_key(&cert_pem, &key_pem).unwrap();
        let (_, cert) = x509_parser::parse_x509_certificate(&certified.cert[0]).unwrap();
        let sans = cert.subject_alternative_name().unwrap().unwrap();
        assert!(matches!(sans.value.general_names[..], [GeneralName::DNSName("a.example.com")]));
        let identifier = cert.extensions().iter().find(|e| e.oid.to_id_string() == "1.3.6.1.5.5.7.1.31").unwrap();
        // RFC 8737: a critical extension with the digest as an octet string.
        assert!(identifier.critical);
        assert_eq!(identifier.value, [&[4, 32][..], &digest].concat());
    }

    #[test]
    fn picks_challenges() {
        let both = &["dns-01", "tls-alpn-01", "http-01"][..];
        for (desc, offered, attempt, want) in [
            ("http-01 first", both, 0, Some(ChallengeType::Http01)),
            ("tls-alpn-01 on retry", both, 1, Some(ChallengeType::TlsAlpn01)),
            ("http-01 again", both, 2, Some(ChallengeType::Http01)),
            ("only tls-alpn-01", &["tls-alpn-01"], 0, Some(ChallengeType::TlsAlpn01)),
            ("only http-01", &["http-01"], 1, Some(ChallengeType::Http01)),
            ("only dns-01", &["dns-01"], 0, None),
        ] {
            let offered: Vec<Challenge> = offered
                .iter()
                .map(|ty| {
                    let json = format!(r#"{{"type":"{ty}","url":"https://ca/1","token":"t","status":"pending"}}"#);
                    serde_json::from_str(&json).unwrap()
                })
                .collect();
            assert_eq!(pick_challenge(&offered, attempt), want, "{desc}");
        }
    }
}
