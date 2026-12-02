package stream

import (
	"context"
	"errors"
	"io"
	"log/slog"
	"slices"
	"testing"

	"connectrpc.com/connect"
)

func TestFollowGoesToLeader(t *testing.T) {
	notLeader := func(leader string) error {
		err := connect.NewError(connect.CodeUnavailable, errors.New("not the leader"))
		err.Meta().Set(LeaderHeader, leader)
		return err
	}
	ctx, cancel := context.WithCancel(context.Background())
	var tried []string
	Follow(ctx, []string{"a:1", "b:1"}, slog.New(slog.NewTextHandler(io.Discard, nil)), func(_ context.Context, addr string) error {
		tried = append(tried, addr)
		switch addr {
		case "a:1":
			return notLeader("c:1") // a standby names a leader not in the list
		case "c:1":
			cancel()
		}
		return nil
	})
	if want := []string{"a:1", "c:1"}; !slices.Equal(tried, want) {
		t.Fatalf("tried %v, want %v", tried, want)
	}
	if Leader(errors.New("plain")) != "" {
		t.Fatal("Leader of a plain error")
	}
}
