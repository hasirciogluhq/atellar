package origin

import (
	"syscall"

	"golang.org/x/sys/unix"
)

// bindControl binds the socket to the domain's VRF and marks it with the
// domain's zone, so routing and conntrack treat it like the domain's traffic.
func bindControl(route Route) func(network, address string, c syscall.RawConn) error {
	return func(_, _ string, c syscall.RawConn) error {
		var err error
		cerr := c.Control(func(fd uintptr) {
			err = unix.SetsockoptString(int(fd), unix.SOL_SOCKET, unix.SO_BINDTODEVICE, route.VRF)
			if err == nil {
				err = unix.SetsockoptInt(int(fd), unix.SOL_SOCKET, unix.SO_MARK, int(route.Zone))
			}
		})
		if cerr != nil {
			return cerr
		}
		return err
	}
}
