package agent

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
	"time"

	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

const (
	logBatch      = 500
	logPollPeriod = 500 * time.Millisecond
)

// logPath is where the runtime writes a container's stdout and stderr; the
// previous file after a rotation is logPath + ".1".
func logPath(dir, namespace, name string) string {
	return filepath.Join(dir, namespace, name+".log")
}

// logEntry is one JSON line of a container log.
type logEntry struct {
	Time   time.Time `json:"time"`
	Stream string    `json:"stream"`
	Log    string    `json:"log"`
}

// logFile reads complete lines of a growing file; a partial last line
// waits until the writer finishes it.
type logFile struct {
	f       *os.File
	partial []byte
}

func (l *logFile) read(fn func(*v1.LogLine)) {
	buf := make([]byte, 32<<10)
	for {
		n, err := l.f.Read(buf)
		data := append(l.partial, buf[:n]...)
		for {
			i := bytes.IndexByte(data, '\n')
			if i < 0 {
				break
			}
			var e logEntry
			if json.Unmarshal(data[:i], &e) == nil {
				fn(&v1.LogLine{Time: timestamppb.New(e.Time), Stream: e.Stream, Text: strings.TrimSuffix(e.Log, "\n")})
			}
			data = data[i+1:]
		}
		l.partial = bytes.Clone(data)
		if err != nil || n == 0 {
			return
		}
	}
}

// serveLog answers one log request: the last r.Tail lines (all kept lines
// when 0), then, when following, new lines until ctx ends. send returns
// false once nobody reads any more.
func serveLog(ctx context.Context, path string, r *v1.LogRequest, send func(*v1.LogData) bool) {
	f, err := os.Open(path)
	if err != nil {
		msg := err.Error()
		if errors.Is(err, fs.ErrNotExist) {
			msg = "no logs yet"
		}
		send(&v1.LogData{Id: r.GetId(), Error: msg, Done: true})
		return
	}
	cur := &logFile{f: f}
	defer func() { cur.f.Close() }()

	var lines []*v1.LogLine
	keep := func(l *v1.LogLine) {
		lines = append(lines, l)
		if r.GetTail() > 0 && len(lines) > int(r.GetTail()) {
			lines = lines[1:]
		}
	}
	if prev, err := os.Open(path + ".1"); err == nil {
		(&logFile{f: prev}).read(keep)
		prev.Close()
	}
	cur.read(keep)
	flush := func() bool {
		for len(lines) > 0 {
			n := min(len(lines), logBatch)
			if !send(&v1.LogData{Id: r.GetId(), Lines: lines[:n]}) {
				return false
			}
			lines = lines[n:]
		}
		return true
	}
	if !flush() {
		return
	}
	if !r.GetFollow() {
		send(&v1.LogData{Id: r.GetId(), Done: true})
		return
	}
	add := func(l *v1.LogLine) { lines = append(lines, l) }
	t := time.NewTicker(logPollPeriod)
	defer t.Stop()
	for {
		select {
		case <-ctx.Done():
			send(&v1.LogData{Id: r.GetId(), Done: true})
			return
		case <-t.C:
		}
		cur.read(add)
		// Rotated: the open file became ".1"; it was read to its end above.
		if st, err := os.Stat(path); err == nil {
			if open, err := cur.f.Stat(); err == nil && !os.SameFile(st, open) {
				if next, err := os.Open(path); err == nil {
					cur.f.Close()
					cur = &logFile{f: next}
					cur.read(add)
				}
			}
		}
		if !flush() {
			return
		}
	}
}
