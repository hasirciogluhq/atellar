// Package scheduler picks the node for a container (pure).
package scheduler

import (
	"errors"
	"slices"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// ErrNoNode means no node satisfies the request; the container stays pending.
var ErrNoNode = errors.New("no node fits")

// Node is a schedulable node with what is still free on it.
type Node struct {
	Name           string
	Labels         map[string]string
	FreeCPU        int64 // millis
	FreeMemory     int64 // bytes
	RuntimeClasses []v1.RuntimeClass
}

// Request is what a container needs.
type Request struct {
	CPU, Memory  int64
	NodeSelector map[string]string
	RuntimeClass v1.RuntimeClass
	// Siblings counts containers of the same owner per node, to spread replicas.
	Siblings map[string]int
}

// Pick returns the index of the best node: fewest siblings, then most free
// memory, then name. The caller subtracts the request from the chosen node
// when it places several containers in one pass.
func Pick(nodes []Node, r Request) (int, error) {
	best := -1
	for i, n := range nodes {
		if !store.Matches(r.NodeSelector, n.Labels) || n.FreeCPU < r.CPU || n.FreeMemory < r.Memory ||
			r.RuntimeClass != v1.RuntimeClass_RUNTIME_CLASS_UNSPECIFIED && !slices.Contains(n.RuntimeClasses, r.RuntimeClass) {
			continue
		}
		if best < 0 || better(n, nodes[best], r.Siblings) {
			best = i
		}
	}
	if best < 0 {
		return 0, ErrNoNode
	}
	return best, nil
}

func better(a, b Node, siblings map[string]int) bool {
	if sa, sb := siblings[a.Name], siblings[b.Name]; sa != sb {
		return sa < sb
	}
	if a.FreeMemory != b.FreeMemory {
		return a.FreeMemory > b.FreeMemory
	}
	return a.Name < b.Name
}
