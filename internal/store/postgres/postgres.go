// Package postgres is the PostgreSQL store.
//
// Kind tables share one generic implementation driven by store.Kind (table
// name, typed columns and their values), so a new kind needs only a migration;
// the statements are built from the descriptor because sqlc cannot generate
// one query for many tables. The fixed tables (request IDs, counters, keys,
// leases, audit log, flows, notifications) use the sqlc-generated queries in
// db.
//
// Every write runs pg_notify in its transaction, and each Store LISTENs on one
// connection and publishes what arrives to its broker (notify.go), so
// subscribers see the writes of every process, their own included, exactly
// once and in commit order.
package postgres

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"math"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgxpool"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/events"
	"github.com/hasirciogluhq/atellar/internal/store"
	"github.com/hasirciogluhq/atellar/internal/store/postgres/db"
)

// Store implements store.Store on a connection pool plus one listening
// connection.
type Store struct {
	pool   *pgxpool.Pool
	q      *db.Queries
	broker *events.Broker[store.Event]
	cancel context.CancelFunc
	done   chan struct{}
}

// Open connects, applies migrations and starts listening for events. The URL
// may set search_path to keep several stores in one database.
func Open(ctx context.Context, url string) (*Store, error) {
	pool, err := pgxpool.New(ctx, url)
	if err != nil {
		return nil, err
	}
	if err := migrate(ctx, pool); err != nil {
		pool.Close()
		return nil, fmt.Errorf("migrate: %w", err)
	}
	cfg := pool.Config().ConnConfig
	conn, err := listen(ctx, cfg)
	if err != nil {
		pool.Close()
		return nil, fmt.Errorf("listen: %w", err)
	}
	lctx, cancel := context.WithCancel(context.Background())
	s := &Store{pool: pool, q: db.New(pool), broker: events.NewBroker[store.Event](), cancel: cancel, done: make(chan struct{})}
	go s.run(lctx, cfg, conn)
	return s, nil
}

func (s *Store) Close() {
	s.cancel()
	<-s.done
	s.pool.Close()
	s.broker.CloseAll()
}

func (s *Store) Subscribe() *events.Subscription[store.Event] { return s.broker.Subscribe(nil) }

// statements are the SQL of one kind table.
type statements struct {
	insert, update, lock, get, delete, list string
}

var (
	kindStatements = map[*store.Kind]statements{}
	kindsByTable   = map[string]*store.Kind{}
)

func init() {
	for _, k := range store.Kinds {
		t := pgx.Identifier{k.Table}.Sanitize()
		cols := make([]string, 0, len(commonColumns)+len(k.Columns))
		for _, c := range slices.Concat(commonColumns, k.Columns) {
			cols = append(cols, pgx.Identifier{c}.Sanitize())
		}
		params := make([]string, len(cols))
		for i := range params {
			params[i] = "$" + strconv.Itoa(i+1)
		}
		colList, paramList := strings.Join(cols, ", "), strings.Join(params, ", ")
		kindStatements[k] = statements{
			insert: fmt.Sprintf("INSERT INTO %s (%s) VALUES (%s)", t, colList, paramList),
			update: fmt.Sprintf("UPDATE %s SET (%s) = (%s) WHERE id = $1", t, colList, paramList),
			lock:   fmt.Sprintf("SELECT id, resource_version, create_time FROM %s WHERE namespace = $1 AND name = $2 FOR UPDATE", t),
			get:    fmt.Sprintf("SELECT data FROM %s WHERE namespace = $1 AND name = $2", t),
			delete: fmt.Sprintf("DELETE FROM %s WHERE namespace = $1 AND name = $2 RETURNING data", t),
			list:   fmt.Sprintf("SELECT data FROM %s", t),
		}
		kindsByTable[k.Table] = k
	}
}

// commonColumns precede a kind's typed columns; values returns them in this
// order.
var commonColumns = []string{"id", "namespace", "name", "labels", "annotations", "resource_version", "create_time", "update_time", "data"}

func values(k *store.Kind, obj store.Object, data []byte) []any {
	m := obj.GetMeta()
	out := []any{m.Id, m.Namespace, m.Name, jsonMap(m.Labels), jsonMap(m.Annotations), m.ResourceVersion,
		m.CreateTime.AsTime(), m.UpdateTime.AsTime(), data}
	for _, v := range k.Values(obj) {
		out = append(out, v)
	}
	return out
}

func jsonMap(m map[string]string) []byte {
	if m == nil {
		return []byte("{}")
	}
	b, _ := json.Marshal(m)
	return b
}

// now is truncated to the microsecond precision of timestamptz, so the
// create_time column and the object agree.
func now() *timestamppb.Timestamp { return timestamppb.New(time.Now().Truncate(time.Microsecond)) }

func decode(k *store.Kind, data []byte) (store.Object, error) {
	obj := k.New()
	// Unknown fields come from a newer replica during a rolling upgrade.
	if err := (protojson.UnmarshalOptions{DiscardUnknown: true}).Unmarshal(data, obj); err != nil {
		return nil, err
	}
	return obj, nil
}

// stamp gives obj the next resource version and returns its protojson.
func stamp(ctx context.Context, q *db.Queries, obj store.Object) ([]byte, error) {
	rv, err := q.NextResourceVersion(ctx)
	if err != nil {
		return nil, err
	}
	obj.GetMeta().ResourceVersion = rv
	return protojson.Marshal(obj)
}

func hasCode(err error, codes ...string) bool {
	var pgErr *pgconn.PgError
	return errors.As(err, &pgErr) && slices.Contains(codes, pgErr.Code)
}

func (s *Store) Get(ctx context.Context, k *store.Kind, namespace, name string) (store.Object, error) {
	if !k.Namespaced {
		namespace = ""
	}
	var data []byte
	err := s.pool.QueryRow(ctx, kindStatements[k].get, namespace, name).Scan(&data)
	if errors.Is(err, pgx.ErrNoRows) {
		return nil, store.ErrNotFound
	}
	if err != nil {
		return nil, err
	}
	return decode(k, data)
}

func (s *Store) List(ctx context.Context, k *store.Kind, opts store.ListOptions) ([]store.Object, error) {
	var conds []string
	var args []any
	where := func(col string, v any) {
		args = append(args, v)
		conds = append(conds, pgx.Identifier{col}.Sanitize()+" = $"+strconv.Itoa(len(args)))
	}
	if opts.Namespace != "" {
		where("namespace", opts.Namespace)
	}
	for _, col := range slices.Sorted(maps.Keys(opts.Fields)) {
		if !slices.Contains(k.Columns, col) {
			return nil, nil // like store.Filter: an unknown column matches nothing
		}
		where(col, opts.Fields[col])
	}
	if len(opts.Selector) > 0 {
		args = append(args, jsonMap(opts.Selector))
		conds = append(conds, "labels @> $"+strconv.Itoa(len(args)))
	}
	sql := kindStatements[k].list
	if len(conds) > 0 {
		sql += " WHERE " + strings.Join(conds, " AND ")
	}
	rows, _ := s.pool.Query(ctx, sql+" ORDER BY namespace, name", args...)
	objs, err := pgx.CollectRows(rows, func(r pgx.CollectableRow) (store.Object, error) {
		var data []byte
		if err := r.Scan(&data); err != nil {
			return nil, err
		}
		return decode(k, data)
	})
	// A value an enum or bigint column cannot hold matches nothing.
	if hasCode(err, "22P02", "22003") {
		return nil, nil
	}
	return objs, err
}

func (s *Store) Create(ctx context.Context, k *store.Kind, obj store.Object, requestID string) (store.Object, error) {
	obj = proto.Clone(obj).(store.Object)
	m := obj.GetMeta()
	if !k.Namespaced {
		m.Namespace = ""
	}
	ts := now()
	m.Id, m.CreateTime, m.UpdateTime = store.NewID(k.Prefix), ts, ts
	err := pgx.BeginFunc(ctx, s.pool, func(tx pgx.Tx) error {
		q := db.New(tx)
		data, err := stamp(ctx, q, obj)
		if err != nil {
			return err
		}
		if requestID != "" {
			// Inserted before the object: a concurrent retry blocks here
			// until this transaction ends, then replays its result.
			n, err := q.InsertRequestID(ctx, db.InsertRequestIDParams{Tbl: k.Table, RequestID: requestID, Object: data})
			if err != nil {
				return err
			}
			if n == 0 {
				prev, err := q.GetRequestID(ctx, db.GetRequestIDParams{Tbl: k.Table, RequestID: requestID})
				if err != nil {
					return err
				}
				obj, err = decode(k, prev)
				return err
			}
		}
		if _, err := tx.Exec(ctx, kindStatements[k].insert, values(k, obj, data)...); err != nil {
			if hasCode(err, "23505") {
				return store.ErrExists
			}
			return err
		}
		return notify(ctx, q, k, v1.EventType_EVENT_TYPE_ADDED, data)
	})
	if err != nil {
		return nil, err
	}
	return obj, nil
}

func (s *Store) Update(ctx context.Context, k *store.Kind, obj store.Object) (store.Object, error) {
	obj = proto.Clone(obj).(store.Object)
	m := obj.GetMeta()
	if !k.Namespaced {
		m.Namespace = ""
	}
	stmts := kindStatements[k]
	err := pgx.BeginFunc(ctx, s.pool, func(tx pgx.Tx) error {
		// The row lock orders concurrent writers of one object, so their
		// resource versions grow in commit order.
		var rv int64
		var created time.Time
		err := tx.QueryRow(ctx, stmts.lock, m.Namespace, m.Name).Scan(&m.Id, &rv, &created)
		if errors.Is(err, pgx.ErrNoRows) {
			return store.ErrNotFound
		}
		if err != nil {
			return err
		}
		if m.ResourceVersion != 0 && m.ResourceVersion != rv {
			return store.ErrConflict
		}
		m.CreateTime, m.UpdateTime = timestamppb.New(created), now()
		q := db.New(tx)
		data, err := stamp(ctx, q, obj)
		if err != nil {
			return err
		}
		if _, err := tx.Exec(ctx, stmts.update, values(k, obj, data)...); err != nil {
			return err
		}
		return notify(ctx, q, k, v1.EventType_EVENT_TYPE_MODIFIED, data)
	})
	if err != nil {
		return nil, err
	}
	return obj, nil
}

func (s *Store) Delete(ctx context.Context, k *store.Kind, namespace, name string) (store.Object, error) {
	if !k.Namespaced {
		namespace = ""
	}
	var obj store.Object
	err := pgx.BeginFunc(ctx, s.pool, func(tx pgx.Tx) error {
		var data []byte
		err := tx.QueryRow(ctx, kindStatements[k].delete, namespace, name).Scan(&data)
		if errors.Is(err, pgx.ErrNoRows) {
			return store.ErrNotFound
		}
		if err != nil {
			return err
		}
		if obj, err = decode(k, data); err != nil {
			return err
		}
		q := db.New(tx)
		if data, err = stamp(ctx, q, obj); err != nil {
			return err
		}
		return notify(ctx, q, k, v1.EventType_EVENT_TYPE_DELETED, data)
	})
	if err != nil {
		return nil, err
	}
	return obj, nil
}

func (s *Store) Next(ctx context.Context, counter string) (int64, error) {
	return s.q.NextCounter(ctx, counter)
}

func (s *Store) SetKey(ctx context.Context, key string, value []byte, ttl time.Duration) error {
	return pgx.BeginFunc(ctx, s.pool, func(tx pgx.Tx) error {
		q := db.New(tx)
		if err := q.PruneKeys(ctx); err != nil {
			return err
		}
		return q.SetKey(ctx, db.SetKeyParams{Key: key, Value: value, Ttl: ttl.Seconds()})
	})
}

func (s *Store) ListKeys(ctx context.Context, prefix string) (map[string][]byte, error) {
	rows, err := s.q.ListKeys(ctx, prefix)
	if err != nil {
		return nil, err
	}
	out := make(map[string][]byte, len(rows))
	for _, r := range rows {
		out[r.Key] = r.Value
	}
	return out, nil
}

func (s *Store) DeleteKey(ctx context.Context, key string) error { return s.q.DeleteKey(ctx, key) }

func (s *Store) AcquireLease(ctx context.Context, name, holder string, ttl time.Duration) (string, error) {
	got, err := s.q.AcquireLease(ctx, db.AcquireLeaseParams{Name: name, Holder: holder, Ttl: ttl.Seconds()})
	if errors.Is(err, pgx.ErrNoRows) {
		return s.q.LeaseHolder(ctx, name)
	}
	return got, err
}

func (s *Store) AppendAudit(ctx context.Context, e *v1.AuditEntry) error {
	data, err := protojson.Marshal(e)
	if err != nil {
		return err
	}
	return s.q.AppendAudit(ctx, db.AppendAuditParams{Time: e.GetTime().AsTime(), Subject: e.GetSubject().GetName(), Entry: data})
}

func (s *Store) ListAudit(ctx context.Context, subject string, limit int) ([]*v1.AuditEntry, error) {
	if limit <= 0 {
		limit = store.DefaultLimit
	}
	rows, err := s.q.ListAudit(ctx, db.ListAuditParams{Subject: subject, Max: int32(min(limit, math.MaxInt32))})
	if err != nil {
		return nil, err
	}
	return unmarshalAll[v1.AuditEntry](rows)
}

func (s *Store) AppendFlows(ctx context.Context, flows []*v1.Flow) error {
	params := make([]db.InsertFlowsParams, len(flows))
	for i, f := range flows {
		data, err := protojson.Marshal(f)
		if err != nil {
			return err
		}
		params[i] = db.InsertFlowsParams{EndTime: f.GetEndTime().AsTime(), Namespace: f.GetNamespace(),
			Container: f.GetContainer(), Node: f.GetNode(), Flow: data}
	}
	return pgx.BeginFunc(ctx, s.pool, func(tx pgx.Tx) error {
		q := db.New(tx)
		if err := q.PruneFlows(ctx); err != nil {
			return err
		}
		_, err := q.InsertFlows(ctx, params)
		return err
	})
}

func (s *Store) ListFlows(ctx context.Context, req *v1.FlowsRequest) ([]*v1.Flow, error) {
	limit := req.GetLimit()
	if limit <= 0 {
		limit = store.DefaultLimit
	}
	rows, err := s.q.ListFlows(ctx, db.ListFlowsParams{Namespace: req.GetNamespace(), Container: req.GetContainer(),
		Node: req.GetNode(), Max: limit})
	if err != nil {
		return nil, err
	}
	return unmarshalAll[v1.Flow](rows)
}

func unmarshalAll[T any, P interface {
	*T
	proto.Message
}](rows [][]byte) ([]P, error) {
	out := make([]P, len(rows))
	for i, data := range rows {
		out[i] = P(new(T))
		if err := (protojson.UnmarshalOptions{DiscardUnknown: true}).Unmarshal(data, out[i]); err != nil {
			return nil, err
		}
	}
	return out, nil
}
