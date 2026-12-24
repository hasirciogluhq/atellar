use std::time::Duration;

use atellar_api::v1::{self, FailurePolicy, NodeState};

/// Without heartbeats for this long a node is not ready; nothing moves yet.
const NOT_READY_AFTER: Duration = Duration::from_secs(30);
/// Unreachable by the Manager and its peers for this long a node is lost and
/// its reschedulable containers move. Always longer than the agent waits
/// before it fences itself.
const LOST_AFTER: Duration = Duration::from_secs(5 * 60);

/// A node's state from the time since its last heartbeat and since a peer last
/// reported it reachable over the backbone.
pub fn node_state(heartbeat: Duration, peers: Option<Duration>) -> NodeState {
    if heartbeat < NOT_READY_AFTER {
        NodeState::Ready
    } else if heartbeat < LOST_AFTER || peers.is_some_and(|p| p < LOST_AFTER) {
        NodeState::NotReady
    } else {
        NodeState::Lost
    }
}

/// Whether a container on a lost node is recreated elsewhere: workload replicas
/// and standalone containers unless they ask to stay; those of DaemonSets never
/// move.
pub fn movable(c: &v1::Container) -> bool {
    c.failure_policy != FailurePolicy::Stay
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states() {
        let minutes = |n: u64| Duration::from_secs(60 * n);
        for (name, heartbeat, peers, want) in [
            ("fresh heartbeat", Duration::from_secs(5), None, NodeState::Ready),
            ("missed heartbeats", minutes(1), None, NodeState::NotReady),
            ("peers still reach it", minutes(60), Some(minutes(1)), NodeState::NotReady),
            ("peers lost it too", minutes(6), Some(minutes(6)), NodeState::Lost),
            ("never seen by a peer", minutes(6), None, NodeState::Lost),
        ] {
            assert_eq!(node_state(heartbeat, peers), want, "{name}");
        }
    }
}
