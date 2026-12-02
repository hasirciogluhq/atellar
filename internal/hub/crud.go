package hub

import (
	"context"
	"errors"
	"fmt"
	"net/http"

	"connectrpc.com/connect"
	"google.golang.org/protobuf/reflect/protoreflect"
	"google.golang.org/protobuf/reflect/protoregistry"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/auth"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// kindAPI serves the standard methods of one kind from the store, the ones
// its protobuf service declares. Hooks run
// inside the handlers: prepare validates and fills a new object, update
// merges a requested change into the stored object, remove runs before a
// delete, view filters what a reader sees.
type kindAPI[M any, T interface {
	*M
	store.Object
}, C any, L any, E any] struct {
	kind *store.Kind
	// Service and method names: NamespaceService, Namespace, Namespaces.
	service, singular, plural string
	// fromCreate extracts the object and request ID of a Create request; nil
	// means the kind has no generic Create.
	fromCreate func(*C) (T, string)
	list       func([]T) *L
	event      func(v1.EventType, T) *E
	prepare    func(context.Context, T) error
	update     func(ctx context.Context, old, req T) (T, error)
	remove     func(context.Context, T) error
	view       func(T) T
}

func (k kindAPI[M, T, C, L, E]) proc(method string) string {
	return "/atellar.v1." + k.service + "/" + method
}

func (k kindAPI[M, T, C, L, E]) mount(h *Hub, mux *http.ServeMux) {
	table := store.Table[T]{S: h.store, Kind: k.kind}
	opts := h.handlerOptions()
	desc, err := protoregistry.GlobalFiles.FindDescriptorByName(protoreflect.FullName("atellar.v1." + k.service))
	if err != nil {
		panic(err)
	}
	methods := desc.(protoreflect.ServiceDescriptor).Methods()
	has := func(m string) bool { return methods.ByName(protoreflect.Name(m)) != nil }

	if has("List" + k.plural) {
		mux.Handle(k.proc("List"+k.plural), connect.NewUnaryHandler(k.proc("List"+k.plural),
			func(ctx context.Context, req *connect.Request[v1.ListRequest]) (*connect.Response[L], error) {
				allowed, err := h.readable(ctx, k.kind, req.Msg.GetNamespace())
				if err != nil {
					return nil, err
				}
				sel, err := store.ParseSelector(req.Msg.GetLabelSelector())
				if err != nil {
					return nil, connect.NewError(connect.CodeInvalidArgument, err)
				}
				items, err := table.List(ctx, store.ListOptions{Namespace: req.Msg.GetNamespace(), Selector: sel})
				if err != nil {
					return nil, storeErr(err)
				}
				out := items[:0]
				for _, it := range items {
					if allowed(it.GetMeta().GetNamespace()) {
						out = append(out, k.show(it))
					}
				}
				return connect.NewResponse(k.list(out)), nil
			}, opts...))

	}
	if has("Get" + k.singular) {
		mux.Handle(k.proc("Get"+k.singular), connect.NewUnaryHandler(k.proc("Get"+k.singular),
			func(ctx context.Context, req *connect.Request[v1.GetRequest]) (*connect.Response[M], error) {
				if err := h.authorize(ctx, k.kind.Table, auth.Read, req.Msg.GetNamespace()); err != nil {
					return nil, err
				}
				obj, err := table.Get(ctx, req.Msg.GetNamespace(), req.Msg.GetName())
				if err != nil {
					return nil, storeErr(err)
				}
				return connect.NewResponse((*M)(k.show(obj))), nil
			}, opts...))

	}
	if has("Watch" + k.plural) {
		mux.Handle(k.proc("Watch"+k.plural), connect.NewServerStreamHandler(k.proc("Watch"+k.plural),
			func(ctx context.Context, req *connect.Request[v1.WatchRequest], s *connect.ServerStream[E]) error {
				allowed, err := h.readable(ctx, k.kind, req.Msg.GetNamespace())
				if err != nil {
					return err
				}
				sel, err := store.ParseSelector(req.Msg.GetLabelSelector())
				if err != nil {
					return connect.NewError(connect.CodeInvalidArgument, err)
				}
				events, err := store.Watch(ctx, h.store, k.kind, store.ListOptions{Namespace: req.Msg.GetNamespace(), Selector: sel})
				if err != nil {
					return storeErr(err)
				}
				for e := range events {
					var obj T
					if e.Object != nil {
						if !allowed(e.Object.GetMeta().GetNamespace()) {
							continue
						}
						obj = k.show(e.Object.(T))
					}
					if err := s.Send(k.event(e.Type, obj)); err != nil {
						return err
					}
				}
				return ctx.Err()
			}, opts...))

	}
	if k.fromCreate != nil {
		mux.Handle(k.proc("Create"+k.singular), connect.NewUnaryHandler(k.proc("Create"+k.singular),
			func(ctx context.Context, req *connect.Request[C]) (*connect.Response[M], error) {
				obj, requestID := k.fromCreate(req.Msg)
				if obj.GetMeta() == nil {
					return nil, connect.NewError(connect.CodeInvalidArgument, errors.New("meta is required"))
				}
				res, err := h.create(ctx, k.kind, obj, requestID, func(o store.Object) error {
					if k.prepare == nil {
						return nil
					}
					return k.prepare(ctx, o.(T))
				})
				if err != nil {
					return nil, err
				}
				return connect.NewResponse((*M)(k.show(res.(T)))), nil
			}, opts...))
	}
	if has("Update" + k.singular) {
		mux.Handle(k.proc("Update"+k.singular), connect.NewUnaryHandler(k.proc("Update"+k.singular),
			func(ctx context.Context, req *connect.Request[M]) (*connect.Response[M], error) {
				msg := T(req.Msg)
				m := msg.GetMeta()
				if err := h.authorize(ctx, k.kind.Table, auth.Write, m.GetNamespace()); err != nil {
					return nil, err
				}
				old, err := table.Get(ctx, m.GetNamespace(), m.GetName())
				if err != nil {
					return nil, storeErr(err)
				}
				if m.GetResourceVersion() != 0 && m.GetResourceVersion() != old.GetMeta().GetResourceVersion() {
					return nil, storeErr(store.ErrConflict)
				}
				next := msg
				if k.update != nil {
					if next, err = k.update(ctx, old, msg); err != nil {
						return nil, err
					}
				}
				// Identity and system fields never change through Update.
				nm := next.GetMeta()
				nm.Id, nm.ResourceVersion = old.GetMeta().GetId(), old.GetMeta().GetResourceVersion()
				res, err := table.Update(ctx, next)
				if err != nil {
					return nil, storeErr(err)
				}
				return connect.NewResponse((*M)(k.show(res))), nil
			}, opts...))

	}
	if has("Delete" + k.singular) {
		mux.Handle(k.proc("Delete"+k.singular), connect.NewUnaryHandler(k.proc("Delete"+k.singular),
			func(ctx context.Context, req *connect.Request[v1.DeleteRequest]) (*connect.Response[v1.DeleteResponse], error) {
				if err := h.authorize(ctx, k.kind.Table, auth.Write, req.Msg.GetNamespace()); err != nil {
					return nil, err
				}
				if k.remove != nil {
					obj, err := table.Get(ctx, req.Msg.GetNamespace(), req.Msg.GetName())
					if err != nil {
						return nil, storeErr(err)
					}
					if err := k.remove(ctx, obj); err != nil {
						return nil, err
					}
				}
				if _, err := table.Delete(ctx, req.Msg.GetNamespace(), req.Msg.GetName()); err != nil {
					return nil, storeErr(err)
				}
				return connect.NewResponse(&v1.DeleteResponse{}), nil
			}, opts...))
	}
}

func (k kindAPI[M, T, C, L, E]) show(obj T) T {
	if k.view == nil {
		return obj
	}
	return k.view(obj)
}

// create authorizes, checks the namespace, runs prepare and stores a new
// object; a known request ID returns the earlier result.
func (h *Hub) create(ctx context.Context, k *store.Kind, obj store.Object, requestID string, prepare func(store.Object) error) (store.Object, error) {
	m := obj.GetMeta()
	if err := h.authorize(ctx, k.Table, auth.Write, m.GetNamespace()); err != nil {
		return nil, err
	}
	if err := validName(m.GetName()); err != nil {
		return nil, connect.NewError(connect.CodeInvalidArgument, err)
	}
	if k.Namespaced {
		if _, err := h.store.Get(ctx, store.Namespaces, "", m.GetNamespace()); err != nil {
			return nil, connect.NewError(connect.CodeFailedPrecondition, fmt.Errorf("namespace %q: %w", m.GetNamespace(), err))
		}
	}
	// A retried request runs prepare again; whatever it allocates is unused
	// because the store returns the first result.
	if prepare != nil {
		if err := prepare(obj); err != nil {
			return nil, err
		}
	}
	res, err := h.store.Create(ctx, k, obj, requestID)
	if err != nil {
		return nil, storeErr(err)
	}
	return res, nil
}

// storeErr maps store errors to Connect codes.
func storeErr(err error) error {
	var ce *connect.Error
	switch {
	case err == nil:
		return nil
	case errors.As(err, &ce):
		return err
	case errors.Is(err, store.ErrNotFound):
		return connect.NewError(connect.CodeNotFound, err)
	case errors.Is(err, store.ErrExists):
		return connect.NewError(connect.CodeAlreadyExists, err)
	case errors.Is(err, store.ErrConflict):
		return connect.NewError(connect.CodeAborted, err)
	case errors.Is(err, context.Canceled):
		return connect.NewError(connect.CodeCanceled, err)
	}
	return connect.NewError(connect.CodeInternal, err)
}

func invalid(format string, args ...any) error {
	return connect.NewError(connect.CodeInvalidArgument, fmt.Errorf(format, args...))
}
