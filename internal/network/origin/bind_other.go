//go:build !linux

package origin

import (
	"errors"
	"fmt"
	"syscall"
)

// bindControl fails: VRFs exist only on Linux.
func bindControl(route Route) func(network, address string, c syscall.RawConn) error {
	return func(string, string, syscall.RawConn) error {
		return fmt.Errorf("origin: bind to VRF %s: %w", route.VRF, errors.ErrUnsupported)
	}
}
