//! The Atellar CA, the certificates it issues and the TLS setup of every
//! connection between Atellar processes.
//!
//! The Hub owns the only CA. Hub and Manager servers present certificates for
//! [`SERVER_NAME`]; nodes get server and client certificates for their
//! backbone IP (origin tunnels), system workloads get client certificates. The
//! identity of every certificate is its URI SAN
//! `atellar://<kind>/<cluster>/<name>`.
//!
//! Clients that do not have the CA yet fetch it once and check it against a
//! pinned hash (SHA-256 of the CA public key), the way kubeadm's
//! `--discovery-token-ca-cert-hash` works.

mod ca;
mod connect;
mod identity;
mod key_pair;
mod pin;
mod serve;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod tls;

pub use ca::{Ca, CertificateRequest, Issued, certificate_request, parse_csr};
pub use connect::{Transport, connect};
pub use identity::{Identity, Kind};
pub use key_pair::{KeyPair, certified_key};
pub use pin::{CaHash, fetch_ca};
pub use serve::{join_limits, limits, listen, serve};
pub use tls::{client_config, server_config};

/// The DNS name every Hub and Manager certificate carries and every client
/// verifies, so certificates do not depend on the dialed address.
pub const SERVER_NAME: &str = "atellar";

/// The largest message a client or server accepts. Snapshots of a big cluster
/// come in batches of 256 resources, which may hold secrets and certificates.
const MAX_MESSAGE: usize = 64 << 20;
/// The most memory its decoded elements may take.
const MAX_DECODED: usize = 4 * MAX_MESSAGE;

/// HTTP/2 pings on connections with open streams find peers that are gone
/// without closing them.
const PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
