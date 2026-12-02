package controller

import (
	"time"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

const (
	// NotReadyAfter without heartbeats a node is NotReady; nothing moves yet.
	NotReadyAfter = 30 * time.Second
	// LostAfter unreachable by the Manager and its peers a node is Lost and
	// its reschedulable containers move. Always above the agent's fenceAfter.
	LostAfter = 5 * time.Minute
)

// NodeState derives a node's state from its last heartbeat and the last
// time any peer reported it reachable over the backbone.
func NodeState(heartbeat, peerSeen, now time.Time) v1.NodeState {
	switch {
	case now.Sub(heartbeat) < NotReadyAfter:
		return v1.NodeState_NODE_STATE_READY
	case now.Sub(heartbeat) < LostAfter || now.Sub(peerSeen) < LostAfter:
		return v1.NodeState_NODE_STATE_NOT_READY
	}
	return v1.NodeState_NODE_STATE_LOST
}

// Movable reports whether a container on a lost node is recreated
// elsewhere: workload replicas and standalone containers unless they ask
// to stay; DaemonSet containers never move.
func Movable(c *v1.Container) bool {
	return c.GetFailurePolicy() != v1.FailurePolicy_FAILURE_POLICY_STAY
}
