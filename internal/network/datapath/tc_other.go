//go:build !linux

package datapath

import "github.com/cilium/ebpf"

func attachClsact(int, *ebpf.Program, bool) error { return ebpf.ErrNotSupported }

func detachClsact(int) error { return nil }
