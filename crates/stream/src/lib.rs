//! The sync protocol of every bidirectional stream: the parent keeps a
//! [`Feed`] per child (the resources that child needs), sends it as a snapshot
//! followed by a synced marker, then only deltas; the child applies them to a
//! [`Mirror`]. Subscribers track dirty keys instead of queueing messages, so a
//! slow child gets the latest value of each changed key and is never dropped.
//! [`follow`] keeps the child's stream open; [`Workload`] is the ready-made
//! child of the system workloads.

mod feed;
mod follow;
mod mirror;
mod workload;

use atellar_api::v1;

pub use feed::{Feed, Items};
pub use follow::{follow, leader, not_leader};
pub use mirror::{Mirror, Update};
pub use workload::{Event, Workload};

/// The stream key of a resource: `<kind>/<id>`.
pub fn key(kind: &str, id: &str) -> String {
    format!("{kind}/{id}")
}

/// The key of an API object: `<kind>/<namespace>/<name>`.
pub fn object_key(kind: &str, meta: &v1::Meta) -> String {
    format!("{kind}/{}/{}", meta.namespace, meta.name)
}
