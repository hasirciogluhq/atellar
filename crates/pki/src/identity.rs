use std::fmt;

use anyhow::{Context, Result};
use rustls::pki_types::CertificateDer;
use x509_parser::extensions::GeneralName;

const SCHEME: &str = "atellar://";

/// Who a certificate belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub kind: Kind,
    pub cluster: String,
    pub name: String,
    /// Extra SANs of an issued certificate: DNS names and IP addresses.
    pub sans: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Hub,
    Manager,
    Node,
    Workload,
}

impl Kind {
    const ALL: [Kind; 4] = [Kind::Hub, Kind::Manager, Kind::Node, Kind::Workload];

    fn as_str(self) -> &'static str {
        match self {
            Kind::Hub => "hub",
            Kind::Manager => "manager",
            Kind::Node => "node",
            Kind::Workload => "workload",
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Identity {
    pub fn new(kind: Kind, cluster: impl Into<String>, name: impl Into<String>) -> Self {
        Self { kind, cluster: cluster.into(), name: name.into(), sans: Vec::new() }
    }

    pub fn with_sans(mut self, sans: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.sans = sans.into_iter().map(Into::into).collect();
        self
    }

    /// Reads the identity of an issued certificate, without its extra SANs.
    pub fn of(cert: &CertificateDer<'_>) -> Result<Self> {
        let (_, cert) = x509_parser::parse_x509_certificate(cert)?;
        let sans = cert.subject_alternative_name()?.map(|e| e.value.general_names.as_slice()).unwrap_or_default();
        sans.iter()
            .find_map(|name| match name {
                GeneralName::URI(uri) => Self::from_uri(uri),
                _ => None,
            })
            .context("certificate has no atellar identity")
    }

    pub(crate) fn uri(&self) -> String {
        format!("{SCHEME}{}/{}/{}", self.kind, self.cluster, self.name)
    }

    fn from_uri(uri: &str) -> Option<Self> {
        let mut parts = uri.strip_prefix(SCHEME)?.splitn(3, '/');
        let kind = parts.next()?;
        let kind = Kind::ALL.into_iter().find(|k| k.as_str() == kind)?;
        Some(Self::new(kind, parts.next()?, parts.next()?))
    }
}
