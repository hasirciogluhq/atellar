package runtime

import (
	"syscall"

	"golang.org/x/sys/unix"
)

// pipeSize is how much output a task can buffer while no agent reads its fifo
// (agent restart) before its writes block. 1MB is the default pipe-max-size.
const pipeSize = 1 << 20

func growPipe(p any) {
	c, ok := p.(syscall.Conn)
	if !ok {
		return
	}
	if rc, err := c.SyscallConn(); err == nil {
		_ = rc.Control(func(fd uintptr) { _, _ = unix.FcntlInt(fd, unix.F_SETPIPE_SZ, pipeSize) })
	}
}
