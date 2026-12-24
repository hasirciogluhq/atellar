use std::net::IpAddr;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use rcgen::string::PrintableString;
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DistinguishedName, DnType, DnValue,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyUsagePurpose, PublicKey, PublicKeyData, SanType, SerialNumber,
};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;

use crate::{CaHash, Identity, Kind, SERVER_NAME};

const CA_VALIDITY: Duration = Duration::from_secs(10 * 365 * 24 * 3600);
const CERT_VALIDITY: Duration = Duration::from_secs(90 * 24 * 3600);
/// Certificates are valid this long before they are issued, for peers whose
/// clock is behind.
const CLOCK_SKEW: Duration = Duration::from_secs(3600);

/// Certificates are renewed this long before they expire.
pub(crate) const RENEW_BEFORE: Duration = Duration::from_secs(30 * 24 * 3600);

/// The certificate authority with its private key.
pub struct Ca {
    issuer: Issuer<'static, rcgen::KeyPair>,
    pem: String,
    hash: CaHash,
}

/// A certificate and its private key as PEM.
#[derive(Clone)]
pub struct Issued {
    pub cert_pem: String,
    pub key_pem: String,
}

/// A CSR and the private key it was made with, as PEM.
pub struct CertificateRequest {
    pub csr_pem: String,
    pub key_pem: String,
}

impl Ca {
    /// Creates a self-signed CA and returns it with its private key as PEM.
    pub fn create(now: SystemTime) -> Result<(Self, String)> {
        let key = generate_key()?;
        let mut params = params([(DnType::CommonName, "atellar-ca")], now, CA_VALIDITY);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages =
            vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
        let cert_pem = params.self_signed(&key)?.pem();
        let key_pem = key.serialize_pem();
        Ok((Self::parse(&cert_pem, &key_pem)?, key_pem))
    }

    /// Loads a CA from PEM.
    pub fn parse(cert_pem: &str, key_pem: &str) -> Result<Self> {
        let cert = CertificateDer::from_pem_slice(cert_pem.as_bytes()).context("CA certificate")?;
        let key = rcgen::KeyPair::from_pem(key_pem).context("CA key")?;
        let (_, parsed) = x509_parser::parse_x509_certificate(&cert)?;
        ensure!(
            parsed.public_key().raw == key.subject_public_key_info(),
            "the CA key does not belong to its certificate"
        );
        Ok(Self { hash: CaHash::of(&cert)?, pem: cert_pem_of(&cert), issuer: Issuer::from_ca_cert_der(&cert, key)? })
    }

    pub fn pem(&self) -> &str {
        &self.pem
    }

    /// The pin printed for join commands.
    pub fn hash(&self) -> CaHash {
        self.hash
    }

    /// Issues a certificate for a public key. Hub and Manager certificates are
    /// server certificates for [`SERVER_NAME`]; node certificates serve and
    /// authenticate; workload certificates only authenticate.
    pub fn sign(&self, key: &impl PublicKeyData, id: &Identity, now: SystemTime) -> Result<String> {
        let subject = [(DnType::OrganizationName, id.cluster.as_str()), (DnType::CommonName, &id.name)];
        let mut params = params(subject, now, CERT_VALIDITY);
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.use_authority_key_identifier_extension = true;
        params.extended_key_usages = match id.kind {
            Kind::Hub | Kind::Manager => vec![ExtendedKeyUsagePurpose::ServerAuth],
            Kind::Node => vec![ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth],
            Kind::Workload => vec![ExtendedKeyUsagePurpose::ClientAuth],
        };
        let sans = &mut params.subject_alt_names;
        if matches!(id.kind, Kind::Hub | Kind::Manager) {
            sans.push(SanType::DnsName(SERVER_NAME.try_into()?));
        }
        for san in id.sans.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
            sans.push(match san.parse::<IpAddr>() {
                Ok(ip) => SanType::IpAddress(ip),
                Err(_) => SanType::DnsName(san.try_into().with_context(|| format!("SAN {san:?}"))?),
            });
        }
        sans.push(SanType::URI(id.uri().try_into()?));
        Ok(params.signed_by(key, &self.issuer)?.pem())
    }

    /// Issues a certificate with a new key.
    pub fn issue(&self, id: &Identity, now: SystemTime) -> Result<Issued> {
        let key = generate_key()?;
        Ok(Issued { cert_pem: self.sign(&key, id, now)?, key_pem: key.serialize_pem() })
    }
}

fn generate_key() -> Result<rcgen::KeyPair, rcgen::Error> {
    rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
}

/// A CSR with a new key. It names no subject: the CA signs the identity it
/// knows the requester by.
pub fn certificate_request() -> Result<CertificateRequest> {
    let key = generate_key()?;
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    Ok(CertificateRequest { csr_pem: params.serialize_request(&key)?.pem()?, key_pem: key.serialize_pem() })
}

/// Checks a CSR's signature and returns its public key.
pub fn parse_csr(csr_pem: &str) -> Result<PublicKey> {
    Ok(CertificateSigningRequestParams::from_pem(csr_pem)?.public_key)
}

pub(crate) fn cert_pem_of(der: &CertificateDer<'_>) -> String {
    let config = pem::EncodeConfig::new().set_line_ending(pem::LineEnding::LF);
    pem::encode_config(&pem::Pem::new("CERTIFICATE", der.to_vec()), config)
}

fn params<'a>(
    subject: impl IntoIterator<Item = (DnType, &'a str)>,
    now: SystemTime,
    validity: Duration,
) -> CertificateParams {
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    for (ty, value) in subject {
        let value = PrintableString::try_from(value).map_or_else(|_| value.into(), DnValue::PrintableString);
        params.distinguished_name.push(ty, value);
    }
    let mut serial: [u8; 16] = rand::random();
    serial[0] &= 0x7f;
    params.serial_number = Some(SerialNumber::from_slice(&serial));
    params.not_before = (now - CLOCK_SKEW).into();
    params.not_after = (now + validity).into();
    params
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rustls::RootCertStore;
    use rustls::client::WebPkiServerVerifier;
    use rustls::client::danger::ServerCertVerifier;
    use rustls::pki_types::{ServerName, UnixTime};
    use rustls::server::WebPkiClientVerifier;
    use x509_parser::public_key::PublicKey;

    use super::*;
    use crate::tls::provider;

    #[test]
    fn issued_certificates_verify_for_their_use() {
        let (ca, key_pem) = Ca::create(SystemTime::now()).unwrap();
        let ca = Ca::parse(ca.pem(), &key_pem).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from_pem_slice(ca.pem().as_bytes()).unwrap()).unwrap();
        let roots = Arc::new(roots);
        let as_server = WebPkiServerVerifier::builder_with_provider(roots.clone(), provider()).build().unwrap();
        let as_client = WebPkiClientVerifier::builder_with_provider(roots, provider()).build().unwrap();

        let hub = Identity::new(Kind::Hub, "", "hub");
        let manager = Identity::new(Kind::Manager, "eu", "manager").with_sans(["10.0.0.1", " hub.example.com ", ""]);
        let node = Identity::new(Kind::Node, "eu", "n1").with_sans(["100.64.0.7"]);
        let ingress = Identity::new(Kind::Workload, "eu", "ingress");
        // The names a certificate serves for, and whether it authenticates clients.
        for (id, serves, not, client) in [
            (&hub, &["atellar"][..], "hub", false),
            (&manager, &["atellar", "10.0.0.1", "hub.example.com"], "10.0.0.2", false),
            (&node, &["100.64.0.7"], "atellar", true),
            (&ingress, &[], "atellar", true),
        ] {
            let cert = ca.issue(id, SystemTime::now()).unwrap().cert_pem;
            let cert = CertificateDer::from_pem_slice(cert.as_bytes()).unwrap();
            let serves_as = |name: &str| {
                let name = ServerName::try_from(name).unwrap();
                as_server.verify_server_cert(&cert, &[], &name, &[], UnixTime::now()).is_ok()
            };
            for name in serves {
                assert!(serves_as(name), "{id:?} does not serve {name}");
            }
            assert!(!serves_as(not), "{id:?} serves {not}");
            assert_eq!(as_client.verify_client_cert(&cert, &[], UnixTime::now()).is_ok(), client, "{id:?} as client");
            assert_eq!(Identity::of(&cert).unwrap(), Identity { sans: vec![], ..id.clone() });
        }
    }

    #[test]
    fn certificate_fields() {
        let now = SystemTime::now();
        let ca = Ca::create(now).unwrap().0;
        let cert = ca.issue(&Identity::new(Kind::Node, "eu", "n1"), now).unwrap().cert_pem;
        for (pem, subject, validity, is_ca) in
            [(ca.pem(), "CN=atellar-ca", CA_VALIDITY, true), (cert.as_str(), "O=eu, CN=n1", CERT_VALIDITY, false)]
        {
            let der = CertificateDer::from_pem_slice(pem.as_bytes()).unwrap();
            let (_, cert) = x509_parser::parse_x509_certificate(&der).unwrap();
            assert_eq!(cert.subject().to_string(), subject);
            assert_eq!(cert.is_ca(), is_ca);
            assert!(cert.key_usage().unwrap().unwrap().value.digital_signature());
            let PublicKey::EC(key) = cert.public_key().parsed().unwrap() else { panic!("not an EC key") };
            assert_eq!(key.key_size(), 256);
            let (from, to) = (cert.validity().not_before.timestamp(), cert.validity().not_after.timestamp());
            assert_eq!((to - from) as u64, (validity + CLOCK_SKEW).as_secs());
        }
    }

    #[test]
    fn signs_requests() {
        let ca = Ca::create(SystemTime::now()).unwrap().0;
        let req = certificate_request().unwrap();
        let cert_pem = ca
            .sign(&parse_csr(&req.csr_pem).unwrap(), &Identity::new(Kind::Node, "eu", "n1"), SystemTime::now())
            .unwrap();
        crate::certified_key(&cert_pem, &req.key_pem).unwrap();
        for garbage in ["nope", ca.pem(), ""] {
            assert!(parse_csr(garbage).is_err());
        }
    }

    #[test]
    fn parse_rejects_a_foreign_key() {
        let ca = Ca::create(SystemTime::now()).unwrap().0;
        let (_, other) = Ca::create(SystemTime::now()).unwrap();
        assert!(Ca::parse(ca.pem(), &other).is_err());
    }
}
