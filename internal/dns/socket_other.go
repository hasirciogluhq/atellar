//go:build !linux

package dns

import (
	"errors"
	"net"
	"syscall"
)

// The server depends on Linux VRF and socket behavior; elsewhere it only
// builds.
var errNotLinux = errors.New("the DNS server needs Linux")

func freebind(string, string, syscall.RawConn) error { return errNotLinux }

type peers struct{}

func newPeers() (*peers, error) { return nil, errNotLinux }

func (*peers) veth(*net.TCPConn) (int, error) { return 0, errNotLinux }

func (*peers) close() {}
