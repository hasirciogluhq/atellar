package postgres

import (
	"context"
	"encoding/json"
	"log/slog"
	"time"

	"github.com/jackc/pgx/v5"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
	"github.com/hasirciogluhq/atellar/internal/store/postgres/db"
)

// notifyMax keeps payloads under the 8000 byte NOTIFY limit; larger ones go
// through the notifications table.
const notifyMax = 7900

// notification is the NOTIFY payload: one event, or the notifications row
// holding it.
type notification struct {
	Table    string          `json:"t,omitempty"`
	Type     v1.EventType    `json:"e,omitempty"`
	Object   json.RawMessage `json:"o,omitempty"`
	Overflow int64           `json:"x,omitempty"`
}

func notify(ctx context.Context, q *db.Queries, k *store.Kind, t v1.EventType, obj []byte) error {
	payload, err := json.Marshal(notification{Table: k.Table, Type: t, Object: obj})
	if err != nil {
		return err
	}
	if len(payload) > notifyMax {
		if err := q.PruneNotifications(ctx); err != nil {
			return err
		}
		id, err := q.InsertNotification(ctx, payload)
		if err != nil {
			return err
		}
		payload, _ = json.Marshal(notification{Overflow: id})
	}
	return q.Notify(ctx, string(payload))
}

// listen opens the listening connection. The channel is the schema name, the
// same current_schema() that writers notify on.
func listen(ctx context.Context, cfg *pgx.ConnConfig) (*pgx.Conn, error) {
	conn, err := pgx.ConnectConfig(ctx, cfg.Copy())
	if err != nil {
		return nil, err
	}
	var channel string
	err = conn.QueryRow(ctx, "SELECT current_schema()").Scan(&channel)
	if err == nil {
		_, err = conn.Exec(ctx, "LISTEN "+pgx.Identifier{channel}.Sanitize())
	}
	if err != nil {
		conn.Close(ctx)
		return nil, err
	}
	return conn, nil
}

// run publishes notifications until ctx ends, reconnecting on failure.
func (s *Store) run(ctx context.Context, cfg *pgx.ConnConfig, conn *pgx.Conn) {
	defer close(s.done)
	for {
		err := s.receive(ctx, conn)
		conn.Close(context.Background())
		if ctx.Err() != nil {
			return
		}
		slog.Warn("store: event listener failed, reconnecting", "err", err)
		for conn = nil; conn == nil; {
			select {
			case <-ctx.Done():
				return
			case <-time.After(time.Second):
			}
			if conn, err = listen(ctx, cfg); err != nil {
				slog.Warn("store: event listener reconnect failed", "err", err)
			}
		}
		// Events sent while nobody listened are lost; subscribers resync
		// from a fresh List. Closing only now also drops anyone who
		// subscribed during the gap.
		s.broker.CloseAll()
	}
}

func (s *Store) receive(ctx context.Context, conn *pgx.Conn) error {
	for {
		n, err := conn.WaitForNotification(ctx)
		if err != nil {
			return err
		}
		var msg notification
		if err := json.Unmarshal([]byte(n.Payload), &msg); err != nil {
			return err
		}
		if msg.Overflow != 0 {
			payload, err := s.q.GetNotification(ctx, msg.Overflow)
			if err != nil {
				return err
			}
			if err := json.Unmarshal(payload, &msg); err != nil {
				return err
			}
		}
		k, ok := kindsByTable[msg.Table]
		if !ok {
			continue // a kind of a newer replica that this process does not know
		}
		obj, err := decode(k, msg.Object)
		if err != nil {
			return err
		}
		s.broker.Publish(store.Event{Type: msg.Type, Kind: k, Object: obj})
	}
}
