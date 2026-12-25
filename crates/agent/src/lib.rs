//! Agent process: it holds the stream to its Manager, runs the node's
//! containers through containerd and programs the node's network. It is the
//! source of truth for what runs on the node and keeps everything running when
//! the Manager is unreachable or the agent itself stops.

mod agent;
mod container;
mod credentials;
mod desired;
mod flows;
mod lease;
mod leftovers;
mod logs;
mod manager;
mod mounts;
mod network;
mod node;
mod probe;
mod public;
mod reconcile;
mod restart;
#[cfg(test)]
mod tests;
mod watch;

pub use agent::{Config, run};
pub use credentials::{Credentials, join};

/// The node's side of the lease, for tests with the Manager's side.
#[cfg(feature = "testing")]
pub mod testing {
    pub use atellar_backbone::Standings;

    pub use crate::lease::Lease;
}
