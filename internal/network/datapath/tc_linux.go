package datapath

import (
	"errors"

	"github.com/cilium/ebpf"
	"github.com/vishvananda/netlink"
	"golang.org/x/sys/unix"
)

// clsactFilter is the one tc filter Atellar owns per device and direction;
// replacing it swaps the program atomically.
func clsactFilter(ifindex int, ingress bool) *netlink.BpfFilter {
	parent := uint32(netlink.HANDLE_MIN_EGRESS)
	if ingress {
		parent = netlink.HANDLE_MIN_INGRESS
	}
	return &netlink.BpfFilter{
		FilterAttrs: netlink.FilterAttrs{
			LinkIndex: ifindex,
			Parent:    parent,
			Handle:    1,
			Priority:  1,
			Protocol:  unix.ETH_P_ALL,
		},
		Name:         "atellar",
		DirectAction: true,
	}
}

func attachClsact(ifindex int, prog *ebpf.Program, ingress bool) error {
	qdisc := &netlink.GenericQdisc{
		QdiscAttrs: netlink.QdiscAttrs{LinkIndex: ifindex, Handle: netlink.MakeHandle(0xffff, 0), Parent: netlink.HANDLE_CLSACT},
		QdiscType:  "clsact",
	}
	if err := netlink.QdiscReplace(qdisc); err != nil {
		return err
	}
	f := clsactFilter(ifindex, ingress)
	f.Fd = prog.FD()
	return netlink.FilterReplace(f)
}

func detachClsact(ifindex int) error {
	for _, ingress := range []bool{true, false} {
		err := netlink.FilterDel(clsactFilter(ifindex, ingress))
		if err != nil && !errors.Is(err, unix.ENOENT) && !errors.Is(err, unix.ENODEV) && !errors.Is(err, unix.EINVAL) {
			return err
		}
	}
	return nil
}
