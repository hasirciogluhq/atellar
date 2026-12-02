package runtime

import (
	"bufio"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"
)

func readLog(t *testing.T, path string) []logEntry {
	t.Helper()
	f, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	var entries []logEntry
	sc := bufio.NewScanner(f)
	sc.Buffer(nil, 4<<20)
	for sc.Scan() {
		var e logEntry
		if err := json.Unmarshal(sc.Bytes(), &e); err != nil {
			t.Fatalf("line %q: %v", sc.Text(), err)
		}
		entries = append(entries, e)
	}
	return entries
}

func TestLogFormat(t *testing.T) {
	path := filepath.Join(t.TempDir(), "c.log")
	l, err := openLog(path)
	if err != nil {
		t.Fatal(err)
	}
	at := time.Date(2026, 1, 2, 3, 4, 5, 6, time.FixedZone("X", 3600))
	if err := l.write("stderr", []byte("hi \"there\"\n"), at); err != nil {
		t.Fatal(err)
	}
	l.close()
	b, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	want := `{"time":"2026-01-02T02:04:05.000000006Z","stream":"stderr","log":"hi \"there\"\n"}` + "\n"
	if string(b) != want {
		t.Errorf("got %s want %s", b, want)
	}
}

func TestLogCopy(t *testing.T) {
	long := strings.Repeat("x", maxLineSize+10)
	tests := []struct {
		name  string
		input string
		want  []string
	}{
		{"lines", "a\nb\n", []string{"a\n", "b\n"}},
		{"partial last line", "a\nb", []string{"a\n", "b"}},
		{"empty lines", "\n\n", []string{"\n", "\n"}},
		{"long line split", long + "\n", []string{long[:maxLineSize], long[maxLineSize:] + "\n"}},
		{"empty", "", nil},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "c.log")
			l, err := openLog(path)
			if err != nil {
				t.Fatal(err)
			}
			l.copy("stdout", strings.NewReader(tt.input))
			l.close()
			var got []string
			for _, e := range readLog(t, path) {
				if e.Stream != "stdout" || e.Time.IsZero() {
					t.Errorf("entry %+v", e)
				}
				got = append(got, e.Log)
			}
			if !slices.Equal(got, tt.want) {
				t.Errorf("got %q want %q", got, tt.want)
			}
		})
	}
}

func TestLogRotate(t *testing.T) {
	path := filepath.Join(t.TempDir(), "c.log")
	line := []byte(strings.Repeat("y", 1<<20) + "\n")
	const writes = 63 // 7 full files of 9 entries
	l, err := openLog(path)
	if err != nil {
		t.Fatal(err)
	}
	for i := range writes {
		if i == writes/2 { // reopening appends, as after an agent restart
			l.close()
			if l, err = openLog(path); err != nil {
				t.Fatal(err)
			}
		}
		if err := l.write("stdout", line, time.Now()); err != nil {
			t.Fatal(err)
		}
	}
	l.close()
	names := []string{path}
	for i := 1; i < maxLogFiles; i++ {
		names = append(names, fmt.Sprintf("%s.%d", path, i))
	}
	total := 0
	for _, n := range names {
		fi, err := os.Stat(n)
		if err != nil {
			t.Fatal(err)
		}
		if fi.Size() > maxLogSize {
			t.Errorf("%s has %d bytes", n, fi.Size())
		}
		total += len(readLog(t, n))
	}
	if _, err := os.Stat(fmt.Sprintf("%s.%d", path, maxLogFiles)); !os.IsNotExist(err) {
		t.Errorf("more than %d files kept: %v", maxLogFiles, err)
	}
	// 9 entries of ~1MB fit in 10MB: the 5 files hold the newest 45 entries.
	if total != 45 {
		t.Errorf("kept %d entries, want 45", total)
	}
}
