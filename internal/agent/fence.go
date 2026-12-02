package agent

import (
	"time"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

// fenceAfter is how long a node may reach neither its Manager nor a
// majority of its peers before it stops its reschedulable containers. It
// stays below the Manager's LostAfter (5m), so a replacement never runs
// next to the original.
const fenceAfter = 4 * time.Minute

// fence decides when a cut-off node stops what the Manager will move.
type fence struct {
	managerSeen time.Time // last moment the Manager stream was up
	quorumSeen  time.Time // last moment a majority of peers was up
}

// observe records the current view; peers are this node's peer states.
func (f *fence) observe(now time.Time, managerUp bool, peers []*v1.PeerState) {
	if managerUp {
		f.managerSeen = now
	}
	up := 0
	for _, p := range peers {
		if p.GetUp() {
			up++
		}
	}
	// No peers: a single-node cluster, which never fences.
	if len(peers) == 0 || 2*up > len(peers) {
		f.quorumSeen = now
	}
}

// fenced reports whether reschedulable containers must stop. A Manager
// outage alone never fences: peers still reach the node.
func (f *fence) fenced(now time.Time) bool {
	return now.Sub(f.managerSeen) > fenceAfter && now.Sub(f.quorumSeen) > fenceAfter
}

// movable reports whether the Manager recreates c elsewhere when its node
// is lost.
func movable(c *v1.Container) bool {
	return c.GetFailurePolicy() != v1.FailurePolicy_FAILURE_POLICY_STAY
}
