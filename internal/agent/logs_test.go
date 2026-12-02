package agent

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"sync"
	"testing"
	"time"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

func writeLog(t *testing.T, path string, from, to int) {
	t.Helper()
	f, err := os.OpenFile(path, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	for i := from; i < to; i++ {
		b, _ := json.Marshal(logEntry{Time: time.Unix(int64(i), 0), Stream: "stdout", Log: fmt.Sprint(i)})
		f.Write(append(b, '\n'))
	}
}

func TestServeLogTail(t *testing.T) {
	path := filepath.Join(t.TempDir(), "api.log")
	writeLog(t, path+".1", 0, 5)
	writeLog(t, path, 5, 10)
	tests := []struct {
		tail        int32
		first, last string
		n           int
	}{
		{0, "0", "9", 10},
		{3, "7", "9", 3},
		{7, "3", "9", 7},
	}
	for _, tt := range tests {
		t.Run(fmt.Sprint(tt.tail), func(t *testing.T) {
			var got []*v1.LogLine
			done := false
			serveLog(context.Background(), path, &v1.LogRequest{Id: "x", Tail: tt.tail}, func(d *v1.LogData) bool {
				got = append(got, d.GetLines()...)
				done = done || d.GetDone()
				return true
			})
			if !done || len(got) != tt.n || got[0].GetText() != tt.first || got[len(got)-1].GetText() != tt.last {
				t.Fatalf("done=%v lines=%v", done, got)
			}
		})
	}
}

func TestServeLogFollowRotation(t *testing.T) {
	path := filepath.Join(t.TempDir(), "api.log")
	writeLog(t, path, 0, 2)
	ctx, cancel := context.WithCancel(context.Background())
	var mu sync.Mutex
	var got []string
	finished := make(chan struct{})
	go func() {
		serveLog(ctx, path, &v1.LogRequest{Id: "x", Follow: true}, func(d *v1.LogData) bool {
			mu.Lock()
			defer mu.Unlock()
			for _, l := range d.GetLines() {
				got = append(got, l.GetText())
			}
			return true
		})
		close(finished)
	}()
	count := func() int { mu.Lock(); defer mu.Unlock(); return len(got) }
	wait := func(n int) {
		deadline := time.Now().Add(5 * time.Second)
		for count() < n {
			if time.Now().After(deadline) {
				t.Fatalf("got %v, want %d lines", got, n)
			}
			time.Sleep(20 * time.Millisecond)
		}
	}
	wait(2)
	// A partial line is not sent until it is complete.
	f, _ := os.OpenFile(path, os.O_APPEND|os.O_WRONLY, 0)
	f.WriteString(`{"time":"2026-01-01T00:00:00Z","stream":"stdout","log":"2"`)
	time.Sleep(3 * logPollPeriod)
	if count() != 2 {
		t.Fatalf("partial line sent: %v", got)
	}
	f.WriteString("}\n")
	f.Close()
	wait(3)
	if err := os.Rename(path, path+".1"); err != nil {
		t.Fatal(err)
	}
	writeLog(t, path, 3, 5)
	wait(5)
	cancel()
	<-finished
	if want := "0 1 2 3 4"; fmt.Sprint(got) != "["+want+"]" {
		t.Fatalf("got %v, want [%s]", got, want)
	}
}
