package postgres

import (
	"context"
	"net/url"
	"os"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/reflect/protoreflect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
	"github.com/hasirciogluhq/atellar/internal/store/storetest"
)

// testDB creates a fresh schema in the database of ATELLAR_TEST_DATABASE_URL
// and returns a URL whose search_path selects it, plus a connection to it.
func testDB(t *testing.T) (string, *pgx.Conn) {
	base := os.Getenv("ATELLAR_TEST_DATABASE_URL")
	if base == "" {
		t.Skip("ATELLAR_TEST_DATABASE_URL not set")
	}
	ctx := context.Background()
	admin, err := pgx.Connect(ctx, base)
	if err != nil {
		t.Fatal(err)
	}
	schema := store.NewID("storetest")
	if _, err := admin.Exec(ctx, "CREATE SCHEMA "+schema); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		_, _ = admin.Exec(ctx, "DROP SCHEMA "+schema+" CASCADE")
		_ = admin.Close(ctx)
	})
	u, err := url.Parse(base)
	if err != nil {
		t.Fatal(err)
	}
	q := u.Query()
	q.Set("search_path", schema)
	u.RawQuery = q.Encode()
	if _, err := admin.Exec(ctx, "SET search_path TO "+schema); err != nil {
		t.Fatal(err)
	}
	return u.String(), admin
}

func open(t *testing.T, url string) *Store {
	t.Helper()
	s, err := Open(t.Context(), url)
	if err != nil {
		t.Fatal(err)
	}
	return s
}

func TestConformance(t *testing.T) {
	storetest.Run(t, func(t *testing.T) store.Store {
		url, _ := testDB(t)
		return open(t, url)
	})
}

func nextEvent(t *testing.T, sub <-chan store.Event) store.Event {
	t.Helper()
	select {
	case e, ok := <-sub:
		if !ok {
			t.Fatal("subscription closed")
		}
		return e
	case <-time.After(5 * time.Second):
		t.Fatal("no event")
		return store.Event{}
	}
}

func TestSubscribeAcrossStores(t *testing.T) {
	url, _ := testDB(t)
	a, b := open(t, url), open(t, url)
	defer a.Close()
	defer b.Close()
	subA, subB := a.Subscribe(), b.Subscribe()
	ctx := t.Context()

	big := strings.Repeat("x", 10_000) // over the NOTIFY limit
	tests := []struct {
		name  string
		write func() (store.Object, error)
		typ   v1.EventType
	}{
		{"create", func() (store.Object, error) {
			return a.Create(ctx, store.Configs, &v1.Config{Meta: &v1.Meta{Namespace: "n", Name: "c"}}, "")
		}, v1.EventType_EVENT_TYPE_ADDED},
		{"large create", func() (store.Object, error) {
			return a.Create(ctx, store.Configs, &v1.Config{Meta: &v1.Meta{Namespace: "n", Name: "big",
				Annotations: map[string]string{"big": big}}}, "")
		}, v1.EventType_EVENT_TYPE_ADDED},
		{"large update from the other store", func() (store.Object, error) {
			return b.Update(ctx, store.Configs, &v1.Config{Meta: &v1.Meta{Namespace: "n", Name: "big",
				Labels: map[string]string{"k": "v"}, Annotations: map[string]string{"big": big}}})
		}, v1.EventType_EVENT_TYPE_MODIFIED},
		{"large delete", func() (store.Object, error) { return a.Delete(ctx, store.Configs, "n", "big") },
			v1.EventType_EVENT_TYPE_DELETED},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			obj, err := tc.write()
			if err != nil {
				t.Fatal(err)
			}
			for _, sub := range []<-chan store.Event{subA.C(), subB.C()} {
				e := nextEvent(t, sub)
				if e.Type != tc.typ || e.Kind != store.Configs || !proto.Equal(e.Object, obj) {
					t.Fatalf("got %v %v, want %v %v", e.Type, e.Object, tc.typ, obj)
				}
			}
		})
	}
	// Each write arrived exactly once.
	select {
	case e := <-subA.C():
		t.Fatalf("unexpected event %v", e)
	case e := <-subB.C():
		t.Fatalf("unexpected event %v", e)
	case <-time.After(200 * time.Millisecond):
	}
}

func TestListenerReconnects(t *testing.T) {
	url, admin := testDB(t)
	s := open(t, url)
	defer s.Close()
	ctx := t.Context()
	sub := s.Subscribe()
	if _, err := admin.Exec(ctx, `SELECT pg_terminate_backend(pid) FROM pg_stat_activity
		WHERE query LIKE 'LISTEN %' AND query LIKE '%' || current_schema() || '%'`); err != nil {
		t.Fatal(err)
	}
	// Events may have been missed, so the old subscription ends.
	select {
	case e, ok := <-sub.C():
		if ok {
			t.Fatalf("unexpected event %v", e)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("subscription not closed after the listener failed")
	}
	sub = s.Subscribe()
	defer sub.Cancel()
	if _, err := s.Create(ctx, store.Configs, &v1.Config{Meta: &v1.Meta{Namespace: "n", Name: "c"}}, ""); err != nil {
		t.Fatal(err)
	}
	if e := nextEvent(t, sub.C()); e.Object.GetMeta().GetName() != "c" {
		t.Fatalf("got %v", e)
	}
}

func TestConcurrentOpen(t *testing.T) {
	url, _ := testDB(t)
	var wg sync.WaitGroup
	for range 4 {
		wg.Go(func() {
			s, err := Open(t.Context(), url)
			if err != nil {
				t.Error(err)
				return
			}
			s.Close()
		})
	}
	wg.Wait()
	open(t, url).Close() // nothing left to apply
}

// TestSchemaMatchesKinds catches a kind, typed column or enum value added in
// Go without a migration.
func TestSchemaMatchesKinds(t *testing.T) {
	url, admin := testDB(t)
	open(t, url).Close()
	ctx := t.Context()
	for _, k := range store.Kinds {
		rows, _ := admin.Query(ctx, `SELECT column_name FROM information_schema.columns
			WHERE table_schema = current_schema() AND table_name = $1`, k.Table)
		got, err := pgx.CollectRows(rows, pgx.RowTo[string])
		if err != nil {
			t.Fatal(err)
		}
		want := slices.Concat(commonColumns, k.Columns)
		slices.Sort(got)
		slices.Sort(want)
		if !slices.Equal(got, want) {
			t.Errorf("table %s has columns %v, want %v", k.Table, got, want)
		}
	}

	enums := map[string]protoreflect.Enum{
		"network_type":     v1.NetworkType(0),
		"node_state":       v1.NodeState(0),
		"container_phase":  v1.ContainerPhase(0),
		"job_phase":        v1.JobPhase(0),
		"service_mode":     v1.ServiceMode(0),
		"ingress_protocol": v1.IngressProtocol(0),
		"subject_type":     v1.SubjectType(0),
		"join_token_kind":  v1.JoinTokenKind(0),
	}
	rows, _ := admin.Query(ctx, `SELECT t.typname, array_agg(e.enumlabel::text ORDER BY e.enumsortorder)
		FROM pg_enum e JOIN pg_type t ON t.oid = e.enumtypid
		WHERE t.typnamespace = current_schema()::regnamespace GROUP BY t.typname`)
	type enumRow struct {
		Name   string
		Labels []string
	}
	got, err := pgx.CollectRows(rows, pgx.RowToStructByPos[enumRow])
	if err != nil {
		t.Fatal(err)
	}
	if len(got) != len(enums) {
		t.Errorf("schema has %d enum types, test knows %d", len(got), len(enums))
	}
	for _, r := range got {
		e, ok := enums[r.Name]
		if !ok {
			t.Errorf("enum type %s not checked", r.Name)
			continue
		}
		var want []string
		values := e.Descriptor().Values()
		for i := range values.Len() {
			want = append(want, store.EnumName(e.Type().New(values.Get(i).Number())))
		}
		slices.Sort(want)
		slices.Sort(r.Labels)
		if !slices.Equal(r.Labels, want) {
			t.Errorf("enum %s has %v, want %v", r.Name, r.Labels, want)
		}
	}
}
