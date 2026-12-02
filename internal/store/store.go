// Package store is the storage interface of the Hub and the Manager: one
// table per kind with typed columns for the fields lists filter on, plus a
// few non-CRUD primitives (counters, keys with expiry, leases, audit log,
// flows). memory and postgres implement it and pass storetest.
package store

import (
	"context"
	"crypto/rand"
	"encoding/base32"
	"errors"
	"fmt"
	"strconv"
	"strings"
	"time"

	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/reflect/protoreflect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/events"
)

var (
	ErrNotFound = errors.New("not found")
	// ErrExists: the name is taken in this namespace.
	ErrExists = errors.New("already exists")
	// ErrConflict: Update with a stale resource version.
	ErrConflict = errors.New("resource version conflict")
)

// DefaultLimit applies to ListAudit and ListFlows without a limit.
const DefaultLimit = 100

// Object is any stored kind.
type Object interface {
	proto.Message
	GetMeta() *v1.Meta
}

// Kind describes one table.
type Kind struct {
	Table      string
	Prefix     string
	Namespaced bool
	New        func() Object
	// Columns are typed columns besides the common ones (id, namespace,
	// name, labels, annotations, resource_version, timestamps). Values
	// returns them in the same order for an object.
	Columns []string
	Values  func(Object) []string
}

// ListOptions filter a List or Watch. Empty fields match everything.
type ListOptions struct {
	Namespace string
	Selector  map[string]string
	// Fields match typed columns exactly.
	Fields map[string]string
}

// Event is one change of one object.
type Event struct {
	Type   v1.EventType
	Kind   *Kind
	Object Object
}

// Store is implemented by memory and postgres.
type Store interface {
	Get(ctx context.Context, k *Kind, namespace, name string) (Object, error)
	// List returns the matching objects ordered by namespace, then name.
	List(ctx context.Context, k *Kind, opts ListOptions) ([]Object, error)
	// Create sets ID, resource version and timestamps. A non-empty requestID
	// that was used before returns the object it created.
	Create(ctx context.Context, k *Kind, obj Object, requestID string) (Object, error)
	// Update replaces the object if its resource version is current; a zero
	// resource version skips the check.
	Update(ctx context.Context, k *Kind, obj Object) (Object, error)
	// Delete returns the deleted object with a new resource version, so
	// watchers order it after earlier writes.
	Delete(ctx context.Context, k *Kind, namespace, name string) (Object, error)
	// Subscribe receives every later write of every kind, also writes made by
	// other processes sharing the same database.
	Subscribe() *events.Subscription[Event]

	// Next returns the next value of a counter that never repeats (starts at 1).
	Next(ctx context.Context, counter string) (int64, error)
	// SetKey stores a value until ttl passes (0 = forever).
	SetKey(ctx context.Context, key string, value []byte, ttl time.Duration) error
	ListKeys(ctx context.Context, prefix string) (map[string][]byte, error)
	DeleteKey(ctx context.Context, key string) error
	// AcquireLease takes or renews a lease and returns its current holder.
	AcquireLease(ctx context.Context, name, holder string, ttl time.Duration) (string, error)

	AppendAudit(ctx context.Context, e *v1.AuditEntry) error
	// ListAudit returns the newest entries first; limit <= 0 means
	// DefaultLimit.
	ListAudit(ctx context.Context, subject string, limit int) ([]*v1.AuditEntry, error)
	// AppendFlows keeps flows for an hour.
	AppendFlows(ctx context.Context, flows []*v1.Flow) error
	// ListFlows returns the newest flows first; a zero limit means
	// DefaultLimit.
	ListFlows(ctx context.Context, req *v1.FlowsRequest) ([]*v1.Flow, error)

	// Close ends every subscription.
	Close()
}

// NewID returns "<prefix>_" followed by 16 random characters.
func NewID(prefix string) string {
	b := make([]byte, 10)
	_, _ = rand.Read(b)
	return prefix + "_" + strings.ToLower(base32.StdEncoding.WithPadding(base32.NoPadding).EncodeToString(b))
}

// Matches reports whether labels contain every pair of selector.
func Matches(selector, labels map[string]string) bool {
	for k, v := range selector {
		if got, ok := labels[k]; !ok || got != v {
			return false
		}
	}
	return true
}

// ParseSelector parses "a=b,c=d".
func ParseSelector(s string) (map[string]string, error) {
	out := map[string]string{}
	for part := range strings.SplitSeq(s, ",") {
		if part = strings.TrimSpace(part); part == "" {
			continue
		}
		k, v, ok := strings.Cut(part, "=")
		if !ok || strings.TrimSpace(k) == "" {
			return nil, fmt.Errorf("invalid selector %q: want key=value", part)
		}
		out[strings.TrimSpace(k)] = strings.TrimSpace(v)
	}
	return out, nil
}

// Filter reports whether obj matches opts; implementations use it after
// loading candidates.
func Filter(k *Kind, obj Object, opts ListOptions) bool {
	m := obj.GetMeta()
	if opts.Namespace != "" && m.GetNamespace() != opts.Namespace {
		return false
	}
	if !Matches(opts.Selector, m.GetLabels()) {
		return false
	}
	if len(opts.Fields) == 0 {
		return true
	}
	values := k.Values(obj)
	for col, want := range opts.Fields {
		i := indexOf(k.Columns, col)
		if i < 0 || values[i] != want {
			return false
		}
	}
	return true
}

func indexOf(list []string, s string) int {
	for i, v := range list {
		if v == s {
			return i
		}
	}
	return -1
}

// EnumName is the short lowercase name stored in enum columns:
// CONTAINER_PHASE_RUNNING -> running.
func EnumName(e protoreflect.Enum) string {
	values := e.Descriptor().Values()
	v := values.ByNumber(e.Number())
	if v == nil {
		// A value from a newer schema; stored as its number.
		return strconv.Itoa(int(e.Number()))
	}
	prefix := strings.TrimSuffix(string(values.Get(0).Name()), "UNSPECIFIED")
	return strings.ToLower(strings.TrimPrefix(string(v.Name()), prefix))
}

// Table is the typed view of one kind.
type Table[T Object] struct {
	S    Store
	Kind *Kind
}

func (t Table[T]) Get(ctx context.Context, namespace, name string) (T, error) {
	obj, err := t.S.Get(ctx, t.Kind, namespace, name)
	return cast[T](obj, err)
}

func (t Table[T]) List(ctx context.Context, opts ListOptions) ([]T, error) {
	objs, err := t.S.List(ctx, t.Kind, opts)
	if err != nil {
		return nil, err
	}
	out := make([]T, len(objs))
	for i, o := range objs {
		out[i] = o.(T)
	}
	return out, nil
}

func (t Table[T]) Create(ctx context.Context, obj T, requestID string) (T, error) {
	res, err := t.S.Create(ctx, t.Kind, obj, requestID)
	return cast[T](res, err)
}

func (t Table[T]) Update(ctx context.Context, obj T) (T, error) {
	res, err := t.S.Update(ctx, t.Kind, obj)
	return cast[T](res, err)
}

func (t Table[T]) Delete(ctx context.Context, namespace, name string) (T, error) {
	res, err := t.S.Delete(ctx, t.Kind, namespace, name)
	return cast[T](res, err)
}

// Mutate reads an object, applies fn and writes it back, retrying on
// conflicts. fn returning false skips the write.
func (t Table[T]) Mutate(ctx context.Context, namespace, name string, fn func(T) bool) (T, error) {
	for {
		obj, err := t.Get(ctx, namespace, name)
		if err != nil || !fn(obj) {
			return obj, err
		}
		res, err := t.Update(ctx, obj)
		if errors.Is(err, ErrConflict) {
			continue
		}
		return res, err
	}
}

func cast[T Object](obj Object, err error) (T, error) {
	var zero T
	if err != nil {
		return zero, err
	}
	return obj.(T), nil
}

// FlowMatches reports whether a flow matches the request's filters.
func FlowMatches(f *v1.Flow, req *v1.FlowsRequest) bool {
	return (req.GetNamespace() == "" || f.GetNamespace() == req.GetNamespace()) &&
		(req.GetContainer() == "" || f.GetContainer() == req.GetContainer()) &&
		(req.GetNode() == "" || f.GetNode() == req.GetNode())
}
