package hub

import (
	"context"
	"strings"

	"connectrpc.com/connect"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/reflect/protoreflect"
	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// writePrefixes mark the methods recorded in the audit log.
var writePrefixes = []string{"Create", "Update", "Delete", "Rollback", "Renew", "Register"}

type auditor struct{ h *Hub }

// auditInterceptor records every write of the public API.
func auditInterceptor(h *Hub) connect.Interceptor { return auditor{h} }

type namer interface {
	GetMeta() *v1.Meta
}

func (a auditor) WrapUnary(next connect.UnaryFunc) connect.UnaryFunc {
	return func(ctx context.Context, req connect.AnyRequest) (connect.AnyResponse, error) {
		proc := req.Spec().Procedure
		method := proc[strings.LastIndex(proc, "/")+1:]
		write := false
		for _, p := range writePrefixes {
			write = write || strings.HasPrefix(method, p)
		}
		res, err := next(ctx, req)
		if !write || strings.HasPrefix(proc, "/atellar.v1.HubService/") {
			return res, err
		}
		e := &v1.AuditEntry{Id: store.NewID("aud"), Time: timestamppb.New(a.h.now()), Action: proc, Result: "ok"}
		if p := auth.From(ctx); p != nil {
			e.Subject = &v1.SubjectRef{Type: store.EnumName(p.Type), Name: p.Name}
		}
		e.Namespace, e.Name = target(req.Any())
		if err != nil {
			e.Result = connect.CodeOf(err).String()
		}
		if aerr := a.h.store.AppendAudit(context.WithoutCancel(ctx), e); aerr != nil {
			a.h.log.Error("audit", "err", aerr)
		}
		return res, err
	}
}

// target finds the namespace and name a request is about: the request
// itself, its meta, or the object a Create request wraps.
func target(msg any) (string, string) {
	type nsName interface {
		GetNamespace() string
		GetName() string
	}
	switch m := msg.(type) {
	case namer:
		return m.GetMeta().GetNamespace(), m.GetMeta().GetName()
	case nsName:
		return m.GetNamespace(), m.GetName()
	case proto.Message:
		r := m.ProtoReflect()
		fields := r.Descriptor().Fields()
		for i := range fields.Len() {
			f := fields.Get(i)
			if f.Kind() != protoreflect.MessageKind || f.IsList() || f.IsMap() || !r.Has(f) {
				continue
			}
			if n, ok := r.Get(f).Message().Interface().(namer); ok {
				return n.GetMeta().GetNamespace(), n.GetMeta().GetName()
			}
		}
	}
	return "", ""
}

func (auditor) WrapStreamingClient(next connect.StreamingClientFunc) connect.StreamingClientFunc {
	return next
}

func (auditor) WrapStreamingHandler(next connect.StreamingHandlerFunc) connect.StreamingHandlerFunc {
	return next
}
