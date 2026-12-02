package hub

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"net/http"
	"time"

	"connectrpc.com/connect"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/store"
)

const maxRevisions = 10

var errNoRevision = errors.New("no such revision")

func (h *Hub) deployments() kindAPI[v1.Deployment, *v1.Deployment, v1.CreateDeploymentRequest, v1.ListDeploymentsResponse, v1.DeploymentEvent] {
	return kindAPI[v1.Deployment, *v1.Deployment, v1.CreateDeploymentRequest, v1.ListDeploymentsResponse, v1.DeploymentEvent]{
		kind: store.Deployments, service: "DeploymentService", singular: "Deployment", plural: "Deployments",
		fromCreate: func(r *v1.CreateDeploymentRequest) (*v1.Deployment, string) {
			return r.GetDeployment(), r.GetRequestId()
		},
		list: func(items []*v1.Deployment) *v1.ListDeploymentsResponse {
			return &v1.ListDeploymentsResponse{Items: items}
		},
		event: func(t v1.EventType, o *v1.Deployment) *v1.DeploymentEvent {
			return &v1.DeploymentEvent{Type: t, Object: o}
		},
		prepare: func(ctx context.Context, d *v1.Deployment) error {
			if err := validateDeployment(d); err != nil {
				return err
			}
			cluster, err := h.place(ctx, d.GetPlacement())
			if err != nil {
				return err
			}
			d.History = nil
			d.Status = &v1.DeploymentStatus{Cluster: cluster}
			record(d, h.now())
			return nil
		},
		update: func(_ context.Context, old, req *v1.Deployment) (*v1.Deployment, error) {
			if err := validateDeployment(req); err != nil {
				return nil, err
			}
			req.Placement, req.History, req.Status = old.Placement, old.History, old.Status
			record(req, h.now())
			return req, nil
		},
	}
}

func validateDeployment(d *v1.Deployment) error {
	if d.GetReplicas() < 0 || d.GetMaxSurge() < 0 || d.GetMaxUnavailable() < 0 {
		return invalid("replicas, maxSurge and maxUnavailable must not be negative")
	}
	if d.MaxSurge == 0 && d.MaxUnavailable == 0 {
		d.MaxSurge = 1
	}
	return validateSpec(d.GetMeta().GetNamespace(), d.GetTemplate().GetSpec())
}

// templateHash identifies a template; containers carry it as their revision.
func templateHash(t *v1.Template) string {
	b, _ := proto.MarshalOptions{Deterministic: true}.Marshal(t)
	sum := sha256.Sum256(b)
	return hex.EncodeToString(sum[:5])
}

// record appends the current template to the history when it changed.
func record(d *v1.Deployment, now time.Time) {
	hash := templateHash(d.GetTemplate())
	var last *v1.DeploymentRevision
	if n := len(d.History); n > 0 {
		last = d.History[n-1]
	}
	if last != nil && last.GetHash() == hash {
		return
	}
	rev := int64(1)
	if last != nil {
		rev = last.GetRevision() + 1
	}
	d.History = append(d.History, &v1.DeploymentRevision{
		Revision: rev, Hash: hash, Template: proto.Clone(d.GetTemplate()).(*v1.Template), CreateTime: timestamppb.New(now),
	})
	if len(d.History) > maxRevisions {
		d.History = d.History[len(d.History)-maxRevisions:]
	}
	d.Status.Revision = rev
}

// mountRollback serves RollbackDeployment: the chosen revision's template
// becomes the newest revision.
func (h *Hub) mountRollback(mux *http.ServeMux) {
	proc := "/atellar.v1.DeploymentService/RollbackDeployment"
	mux.Handle(proc, connect.NewUnaryHandler(proc, func(ctx context.Context, req *connect.Request[v1.RollbackDeploymentRequest]) (*connect.Response[v1.Deployment], error) {
		if err := h.authorize(ctx, "deployments", auth.Write, req.Msg.GetNamespace()); err != nil {
			return nil, err
		}
		table := store.Table[*v1.Deployment]{S: h.store, Kind: store.Deployments}
		var missing bool
		d, err := table.Mutate(ctx, req.Msg.GetNamespace(), req.Msg.GetName(), func(d *v1.Deployment) bool {
			target := req.Msg.GetRevision()
			if target == 0 && len(d.History) > 1 {
				target = d.History[len(d.History)-2].GetRevision()
			}
			for _, r := range d.History {
				if r.GetRevision() == target {
					d.Template = proto.Clone(r.GetTemplate()).(*v1.Template)
					record(d, h.now())
					return true
				}
			}
			missing = true
			return false
		})
		if err != nil {
			return nil, storeErr(err)
		}
		if missing {
			return nil, connect.NewError(connect.CodeNotFound, errNoRevision)
		}
		return connect.NewResponse(d), nil
	}, h.handlerOptions()...))
}
