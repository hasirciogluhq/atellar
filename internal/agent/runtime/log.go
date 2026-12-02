package runtime

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"sync"
	"syscall"
	"time"

	"github.com/containerd/containerd/cio"
	"github.com/containerd/fifo"
)

const (
	maxLogSize  = 10 << 20
	maxLogFiles = 5 // the active file plus path.1 ... path.4
	// maxLineSize splits longer lines into several entries, like Docker's json-file driver.
	maxLineSize = 16 << 10
)

// logFile appends JSON lines to path and rotates it at maxLogSize.
type logFile struct {
	path string
	mu   sync.Mutex
	f    *os.File
	size int64
}

type logEntry struct {
	Time   time.Time `json:"time"`
	Stream string    `json:"stream"`
	// Log keeps the trailing newline; an entry without one is a partial line (Docker's format).
	Log string `json:"log"`
}

func openLog(path string) (*logFile, error) {
	l := &logFile{path: path}
	return l, l.open()
}

func (l *logFile) open() error {
	if err := os.MkdirAll(filepath.Dir(l.path), 0o755); err != nil {
		return err
	}
	f, err := os.OpenFile(l.path, os.O_WRONLY|os.O_APPEND|os.O_CREATE, 0o640)
	if err != nil {
		return err
	}
	fi, err := f.Stat()
	if err != nil {
		f.Close()
		return err
	}
	l.f, l.size = f, fi.Size()
	return nil
}

func (l *logFile) write(stream string, line []byte, t time.Time) error {
	b, err := json.Marshal(logEntry{Time: t.UTC(), Stream: stream, Log: string(line)})
	if err != nil {
		return err
	}
	b = append(b, '\n')
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.f == nil {
		return os.ErrClosed
	}
	if l.size > 0 && l.size+int64(len(b)) > maxLogSize {
		if err := l.rotate(); err != nil {
			return err
		}
	}
	n, err := l.f.Write(b)
	l.size += int64(n)
	return err
}

func (l *logFile) rotate() error {
	err := l.f.Close()
	l.f = nil
	for i := maxLogFiles - 1; i > 0 && err == nil; i-- {
		src := l.path
		if i > 1 {
			src = fmt.Sprintf("%s.%d", l.path, i-1)
		}
		if err = os.Rename(src, fmt.Sprintf("%s.%d", l.path, i)); errors.Is(err, os.ErrNotExist) {
			err = nil
		}
	}
	if err != nil {
		return err
	}
	return l.open()
}

func (l *logFile) close() error {
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.f == nil {
		return nil
	}
	err := l.f.Close()
	l.f = nil
	return err
}

// copy writes every line of r until EOF. A failed write drops the line instead of
// blocking the container on a full pipe.
func (l *logFile) copy(stream string, r io.Reader) {
	br := bufio.NewReaderSize(r, maxLineSize)
	for {
		line, err := br.ReadSlice('\n')
		if len(line) > 0 {
			_ = l.write(stream, line, time.Now())
		}
		if err != nil && err != bufio.ErrBufferFull {
			return
		}
	}
}

// logIO is a task's cio.IO: it reads the stdout and stderr fifos into a logFile.
// The shim keeps a read end of each fifo open, so a task outlives the reader and its
// output waits in the pipe until the next reader attaches.
type logIO struct {
	cfg    cio.Config
	cancel context.CancelFunc
	pipes  []io.Closer
	wg     sync.WaitGroup
}

func newLogIO(cfg cio.Config, log *logFile) (*logIO, error) {
	ctx, cancel := context.WithCancel(context.Background())
	l := &logIO{cfg: cfg, cancel: cancel}
	for _, s := range []struct{ stream, path string }{{"stdout", cfg.Stdout}, {"stderr", cfg.Stderr}} {
		p, err := fifo.OpenFifo(ctx, s.path, syscall.O_RDONLY|syscall.O_CREAT|syscall.O_NONBLOCK, 0o700)
		if err != nil {
			l.Close()
			return nil, err
		}
		l.pipes = append(l.pipes, p)
		l.wg.Add(1)
		go func() {
			defer l.wg.Done()
			growPipe(p)
			log.copy(s.stream, p)
		}()
	}
	return l, nil
}

func (l *logIO) Config() cio.Config { return l.cfg }

// Cancel aborts fifo opens that are still waiting for the shim; open pipes keep
// draining until the shim closes them.
func (l *logIO) Cancel() { l.cancel() }

func (l *logIO) Wait() { l.wg.Wait() }

func (l *logIO) Close() error {
	var errs []error
	for _, p := range l.pipes {
		errs = append(errs, p.Close())
	}
	l.cancel()
	return errors.Join(errs...)
}
