//! The Manager process, the brain of one cluster: it keeps one stream to the
//! Hub, serves the agents and system workloads of its cluster, runs the
//! workload controllers, schedules containers, tracks node health and computes
//! the paths between nodes.
//!
//! Replicas share a database; the one holding the lease is the leader and does
//! everything, the others name it to whoever connects and wait. A leader that
//! loses its lease ends, so its supervisor restarts it as a standby.

// The handlers name the response types that the generated traits leave open.
#![allow(refining_impl_trait)]

mod agents;
mod cluster;
mod connection;
mod control;
mod controller;
mod credentials;
mod feeds;
mod grants;
mod hub;
mod manager;
mod paths;
mod place;
mod probe;
mod reconcile;
mod service;
#[cfg(test)]
mod tests;
mod view;
mod workloads;

pub use credentials::{Credentials, join};
pub use manager::{Config, run};
