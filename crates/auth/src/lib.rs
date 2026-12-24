//! Identities, secrets and authorization.
//!
//! Users, automations and Managers authenticate with random API keys whose
//! SHA-256 hash is stored in the Hub. Nodes and system workloads use signed
//! tokens (HMAC with their cluster key): the Hub records node token hashes in
//! `api_keys` for listing and revocation, while the Manager verifies both kinds
//! with the cluster key alone, so a Manager restarted while the Hub is down
//! still admits its agents and workloads. The containers of a workload with a
//! role get such a signed token, too, which the Hub accepts for the scopes of
//! the role in the namespace of the workload.

mod action;
mod bearer;
mod interceptor;
mod token;

pub use action::{
    ADMIN_SCOPES, Action, BUILTIN_ROLES, MANAGER_SCOPES, NODE_SCOPES, SYSTEM_NAMESPACE, Verb, allows, covers,
    valid_scope, workload_scopes,
};
pub use bearer::{Bearer, Credential};
pub use interceptor::{Authenticator, Interceptor, Principal, principal};
pub use token::{
    Claims, KEY_TTL, claimed_cluster, equal, fingerprint, hash, identity_token, is_signed, keep_renewed, new_secret,
    sign, verify, workload_token,
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The credential is unknown, malformed, expired or revoked.
    #[error("invalid credential")]
    Invalid,
    /// The credential could not be checked.
    #[error(transparent)]
    Backend(#[from] anyhow::Error),
}
