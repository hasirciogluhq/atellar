package controller

import (
	"maps"

	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// DaemonSet keeps one container on every node matching the node selector.
// Containers on lost nodes are kept (they are never moved) and outdated
// containers are replaced one node at a time.
func DaemonSet(ds *v1.DaemonSet, nodes []*v1.Node, owned []*v1.Container) (Result, *v1.DaemonSetStatus) {
	var res Result
	byNode := map[string][]*v1.Container{}
	for _, c := range owned {
		byNode[c.GetStatus().GetNode()] = append(byNode[c.GetStatus().GetNode()], c)
	}
	eligible := map[string]bool{}
	st := &v1.DaemonSetStatus{}
	var outdated []*v1.Container
	unavailable := 0
	for _, n := range nodes {
		name := n.GetMeta().GetName()
		if !store.Matches(ds.GetPlacement().GetNodeSelector(), n.GetMeta().GetLabels()) {
			continue
		}
		eligible[name] = true
		cs := byNode[name]
		if n.GetStatus().GetState() == v1.NodeState_NODE_STATE_LOST {
			continue
		}
		st.Desired++
		if len(cs) == 0 {
			c := fromTemplate(ds.GetMeta().GetNamespace(), Owner("daemonset", ds.GetMeta().GetName()), ds.GetTemplate(), ds.GetPlacement())
			c.FailurePolicy = v1.FailurePolicy_FAILURE_POLICY_STAY
			c.Status = &v1.ContainerStatus{Node: name}
			res.Create = append(res.Create, c)
			unavailable++
			continue
		}
		keep := victims(cs)[len(cs)-1]
		res.Delete = append(res.Delete, victims(cs)[:len(cs)-1]...)
		if ready(keep) {
			st.Ready++
		} else {
			unavailable++
		}
		if !proto.Equal(keep.GetSpec(), ds.GetTemplate().GetSpec()) || !maps.Equal(keep.GetMeta().GetLabels(), ds.GetTemplate().GetLabels()) {
			outdated = append(outdated, keep)
		}
	}
	for node, cs := range byNode {
		if !eligible[node] {
			res.Delete = append(res.Delete, cs...)
		}
	}
	if len(outdated) > 0 && unavailable == 0 {
		res.Delete = append(res.Delete, victims(outdated)[0])
	}
	return res, st
}
