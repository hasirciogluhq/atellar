package datapath

import (
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"net/netip"
	"os"
	"time"

	"github.com/cilium/ebpf/ringbuf"
	"golang.org/x/sys/unix"
)

// Kind is the type of a flow record.
type Kind uint8

const (
	FlowStart  = Kind(containerFlowKindFLOW_START)
	FlowUpdate = Kind(containerFlowKindFLOW_UPDATE) // totals of a running flow, every 10s
	FlowEnd    = Kind(containerFlowKindFLOW_END)
	FlowDrop   = Kind(containerFlowKindFLOW_DROP)
)

// Reason says why the data plane dropped a packet.
type Reason uint8

const (
	ReasonNone        = Reason(containerReasonREASON_NONE)
	ReasonSpoof       = Reason(containerReasonREASON_SPOOF)
	ReasonNDP         = Reason(containerReasonREASON_NDP)
	ReasonDHCP        = Reason(containerReasonREASON_DHCP)
	ReasonNoRoute     = Reason(containerReasonREASON_NO_ROUTE)
	ReasonNoEndpoint  = Reason(containerReasonREASON_NO_ENDPOINT)
	ReasonNoNamespace = Reason(containerReasonREASON_NO_NAMESPACE)
	ReasonInvalid     = Reason(containerReasonREASON_INVALID)
	ReasonBandwidth   = Reason(containerReasonREASON_BANDWIDTH)
)

var reasonNames = map[Reason]string{
	ReasonNone:        "none",
	ReasonSpoof:       "spoof",
	ReasonNDP:         "ndp",
	ReasonDHCP:        "dhcp",
	ReasonNoRoute:     "no_route",
	ReasonNoEndpoint:  "no_endpoint",
	ReasonNoNamespace: "no_namespace",
	ReasonInvalid:     "invalid",
	ReasonBandwidth:   "bandwidth",
}

func (r Reason) String() string {
	if s, ok := reasonNames[r]; ok {
		return s
	}
	return fmt.Sprintf("reason(%d)", r)
}

// Flow is a flow or drop record. Flows are tracked in the container's sending
// direction; drop records count the one dropped packet.
type Flow struct {
	Kind        Kind
	Reason      Reason // drops only
	Time        time.Time
	Start       time.Time
	Ifindex     int    // device the packet was seen on
	NamespaceID uint32 // 0 when unknown
	Proto       uint8
	Src, Dst    netip.AddrPort
	Packets     uint64
	Bytes       uint64
}

// ReadFlows calls fn for every flow record until ctx is done.
func (d *Datapath) ReadFlows(ctx context.Context, fn func(Flow)) error {
	r, err := ringbuf.NewReader(d.container.Flows)
	if err != nil {
		return err
	}
	defer r.Close()
	defer context.AfterFunc(ctx, func() { r.Close() })()

	// Records carry CLOCK_MONOTONIC (bpf_ktime_get_ns) timestamps.
	var now unix.Timespec
	if err := unix.ClockGettime(unix.CLOCK_MONOTONIC, &now); err != nil {
		return err
	}
	boot := time.Now().Add(-time.Duration(now.Nano()))

	var rec ringbuf.Record
	for {
		if err := r.ReadInto(&rec); err != nil {
			if errors.Is(err, os.ErrClosed) {
				return ctx.Err()
			}
			return err
		}
		var v containerFlowRecord
		if _, err := binary.Decode(rec.RawSample, binary.NativeEndian, &v); err != nil {
			return err
		}
		fn(Flow{
			Kind:        Kind(v.Kind),
			Reason:      Reason(v.Reason),
			Time:        boot.Add(time.Duration(v.Time)),
			Start:       boot.Add(time.Duration(v.Start)),
			Ifindex:     int(v.Ifindex),
			NamespaceID: v.NamespaceId,
			Proto:       v.Proto,
			Src:         netip.AddrPortFrom(netip.AddrFrom16(v.Saddr).Unmap(), be16(v.Sport)),
			Dst:         netip.AddrPortFrom(netip.AddrFrom16(v.Daddr).Unmap(), be16(v.Dport)),
			Packets:     v.Packets,
			Bytes:       v.Bytes,
		})
	}
}
