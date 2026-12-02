package stream

import (
	"context"
	"errors"
	"log/slog"
	"slices"
	"time"

	"connectrpc.com/connect"
)

// LeaderHeader carries the leader's address on errors from a Manager
// standby, so clients connect there next.
const LeaderHeader = "Atellar-Leader"

const maxBackoff = 30 * time.Second

// Leader returns the address a standby named in err, or "".
func Leader(err error) string {
	if ce := new(connect.Error); errors.As(err, &ce) {
		return ce.Meta().Get(LeaderHeader)
	}
	return ""
}

// Follow keeps a stream to one of addrs open until ctx ends: run holds the
// stream and returns when it breaks. A standby's leader address is tried
// next at once; any other failure moves to the next address after a
// backoff that grows to 30s and resets once a stream lasted that long.
func Follow(ctx context.Context, addrs []string, log *slog.Logger, run func(ctx context.Context, addr string) error) {
	addrs = slices.Clone(addrs)
	backoff := time.Second
	for i := 0; ctx.Err() == nil; {
		addr := addrs[i%len(addrs)]
		start := time.Now()
		err := run(ctx, addr)
		if ctx.Err() != nil {
			return
		}
		if leader := Leader(err); leader != "" && leader != addr {
			if !slices.Contains(addrs, leader) {
				addrs = append(addrs, leader)
			}
			i = slices.Index(addrs, leader)
			continue
		}
		log.Warn("stream ended", "addr", addr, "err", err)
		if time.Since(start) > maxBackoff {
			backoff = time.Second
		}
		select {
		case <-ctx.Done():
			return
		case <-time.After(backoff):
		}
		backoff = min(2*backoff, maxBackoff)
		i++
	}
}
