package hub

import (
	"context"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// Segments and paths are written by Managers; operators only change the
// trust flag and path overrides, which Managers receive through the feed.
func (h *Hub) segments() kindAPI[v1.Segment, *v1.Segment, struct{}, v1.ListSegmentsResponse, v1.SegmentEvent] {
	return kindAPI[v1.Segment, *v1.Segment, struct{}, v1.ListSegmentsResponse, v1.SegmentEvent]{
		kind: store.Segments, service: "SegmentService", singular: "Segment", plural: "Segments",
		list:  func(items []*v1.Segment) *v1.ListSegmentsResponse { return &v1.ListSegmentsResponse{Items: items} },
		event: func(t v1.EventType, o *v1.Segment) *v1.SegmentEvent { return &v1.SegmentEvent{Type: t, Object: o} },
		update: func(_ context.Context, old, req *v1.Segment) (*v1.Segment, error) {
			old.Trusted = req.GetTrusted()
			return old, nil
		},
	}
}

func (h *Hub) paths() kindAPI[v1.Path, *v1.Path, struct{}, v1.ListPathsResponse, v1.PathEvent] {
	return kindAPI[v1.Path, *v1.Path, struct{}, v1.ListPathsResponse, v1.PathEvent]{
		kind: store.Paths, service: "PathService", singular: "Path", plural: "Paths",
		list:  func(items []*v1.Path) *v1.ListPathsResponse { return &v1.ListPathsResponse{Items: items} },
		event: func(t v1.EventType, o *v1.Path) *v1.PathEvent { return &v1.PathEvent{Type: t, Object: o} },
		update: func(_ context.Context, old, req *v1.Path) (*v1.Path, error) {
			old.Override = req.GetOverride()
			return old, nil
		},
	}
}
