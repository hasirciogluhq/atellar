//! When a cut-off node stops what the Manager will move.

use std::time::Duration;

use atellar_api::v1;
use tokio::time::Instant;

/// How long a node may reach neither its Manager nor a majority of its peers
/// before it stops its reschedulable containers. It stays below the time after
/// which the Manager calls a node lost (5 min), so a replacement never runs
/// next to the original.
const FENCE_AFTER: Duration = Duration::from_secs(4 * 60);

pub struct Fence {
    /// The last moment the Manager stream was up.
    manager_seen: Instant,
    /// The last moment a majority of peers was up.
    quorum_seen: Instant,
}

impl Fence {
    pub fn new(now: Instant) -> Self {
        Self { manager_seen: now, quorum_seen: now }
    }

    /// Records the current view of the node.
    pub fn observe(&mut self, now: Instant, manager_up: bool, peers: &[v1::PeerState]) {
        if manager_up {
            self.manager_seen = now;
        }
        // Without peers it is a single-node cluster, which never fences.
        if peers.is_empty() || 2 * peers.iter().filter(|p| p.up).count() > peers.len() {
            self.quorum_seen = now;
        }
    }

    /// Whether reschedulable containers must stop. A Manager outage alone never
    /// fences: peers still reach the node.
    pub fn fenced(&self, now: Instant) -> bool {
        now - self.manager_seen > FENCE_AFTER && now - self.quorum_seen > FENCE_AFTER
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fences_only_cut_off_nodes() {
        const MINUTE: u64 = 60;
        for (name, manager_up, peers, after, want) in [
            ("manager up", true, &[false, false][..], 10 * MINUTE, false),
            ("manager down, peers up", false, &[true, true, false], 10 * MINUTE, false),
            ("cut off, not long enough", false, &[true, false, false], 3 * MINUTE, false),
            ("cut off", false, &[true, false, false], 5 * MINUTE, true),
            ("half the peers is no majority", false, &[true, false], 5 * MINUTE, true),
            ("single node never fences", false, &[], 60 * MINUTE, false),
        ] {
            let peers: Vec<_> = peers.iter().map(|&up| v1::PeerState { up, ..Default::default() }).collect();
            let start = Instant::now();
            let at = |secs| start + Duration::from_secs(secs);
            let mut fence = Fence::new(start);
            for secs in (0..=after).step_by(30) {
                fence.observe(at(secs), manager_up, &peers);
            }
            assert_eq!(fence.fenced(at(after)), want, "{name}");
        }
    }
}
