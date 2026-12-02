package agent

import (
	"net/netip"
	"time"

	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/network/datapath"
)

// flowsEvery is the export interval of flow records.
const flowsEvery = 10 * time.Second

type flowKey struct {
	ifindex  int
	proto    uint8
	src, dst netip.AddrPort
	reason   datapath.Reason
}

type flowTotals struct {
	start            time.Time
	end              time.Time
	packets, bytes   uint64
	sentP, sentBytes uint64 // totals already exported
	dropped          bool
	ended            bool
}

// flowTable turns the datapath's running totals and drop records into one
// record per flow and export interval, carrying what happened in it.
type flowTable struct {
	flows map[flowKey]*flowTotals
}

func newFlowTable() *flowTable { return &flowTable{flows: map[flowKey]*flowTotals{}} }

func (t *flowTable) add(f datapath.Flow) {
	k := flowKey{ifindex: f.Ifindex, proto: f.Proto, src: f.Src, dst: f.Dst}
	if f.Kind == datapath.FlowDrop {
		k.reason = f.Reason
	}
	e := t.flows[k]
	if e == nil {
		e = &flowTotals{start: f.Start}
		t.flows[k] = e
	}
	switch f.Kind {
	case datapath.FlowDrop:
		e.dropped = true
		e.packets++
		e.bytes += f.Bytes
		e.end = f.Time
	case datapath.FlowEnd:
		e.ended, e.end = true, f.Time
		e.packets, e.bytes = f.Packets, f.Bytes
	default:
		e.packets, e.bytes = f.Packets, f.Bytes
	}
}

// container names the container behind a host veth.
type containerOf func(ifindex int) (namespace, name string)

// export returns the records of the interval and forgets ended flows.
func (t *flowTable) export(cluster, node string, who containerOf) []*v1.Flow {
	var out []*v1.Flow
	for k, e := range t.flows {
		if e.packets > e.sentP {
			ns, name := who(k.ifindex)
			f := &v1.Flow{
				StartTime: timestamppb.New(e.start), Cluster: cluster, Node: node, Namespace: ns, Container: name,
				Src: k.src.Addr().String(), Dst: k.dst.Addr().String(), SrcPort: uint32(k.src.Port()), DstPort: uint32(k.dst.Port()),
				Protocol: protocolOf(k.proto), Packets: e.packets - e.sentP, Bytes: e.bytes - e.sentBytes,
				Verdict: v1.FlowVerdict_FLOW_VERDICT_FORWARDED,
			}
			if !e.end.IsZero() {
				f.EndTime = timestamppb.New(e.end)
			}
			if e.dropped {
				f.Verdict, f.DropReason = v1.FlowVerdict_FLOW_VERDICT_DROPPED, k.reason.String()
			}
			out = append(out, f)
		}
		e.sentP, e.sentBytes = e.packets, e.bytes
		if e.ended || e.dropped {
			delete(t.flows, k)
		}
	}
	return out
}

func protocolOf(p uint8) v1.Protocol {
	switch p {
	case 6:
		return v1.Protocol_PROTOCOL_TCP
	case 17:
		return v1.Protocol_PROTOCOL_UDP
	}
	return v1.Protocol_PROTOCOL_UNSPECIFIED
}
