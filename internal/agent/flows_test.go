package agent

import (
	"net/netip"
	"testing"
	"time"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/network/datapath"
)

func TestFlowTable(t *testing.T) {
	src, dst := netip.MustParseAddrPort("10.128.0.2:40000"), netip.MustParseAddrPort("10.128.0.3:80")
	flow := func(kind datapath.Kind, packets, bytes uint64) datapath.Flow {
		return datapath.Flow{Kind: kind, Ifindex: 7, Proto: 6, Src: src, Dst: dst, Packets: packets, Bytes: bytes, Start: time.Unix(100, 0), Time: time.Unix(110, 0)}
	}
	who := func(int) (string, string) { return "web", "api-1" }
	type want struct {
		packets, bytes uint64
		verdict        v1.FlowVerdict
	}
	tests := []struct {
		name    string
		records []datapath.Flow
		want    []want
	}{
		{"start then update", []datapath.Flow{flow(datapath.FlowStart, 1, 60), flow(datapath.FlowUpdate, 10, 1000)}, []want{{10, 1000, v1.FlowVerdict_FLOW_VERDICT_FORWARDED}}},
		{"no traffic since last export", nil, nil},
		{"delta only", []datapath.Flow{flow(datapath.FlowUpdate, 15, 1500)}, []want{{5, 500, v1.FlowVerdict_FLOW_VERDICT_FORWARDED}}},
		{"end", []datapath.Flow{flow(datapath.FlowEnd, 16, 1560)}, []want{{1, 60, v1.FlowVerdict_FLOW_VERDICT_FORWARDED}}},
		{"drops count packets", []datapath.Flow{
			{Kind: datapath.FlowDrop, Reason: datapath.ReasonSpoof, Ifindex: 7, Proto: 17, Src: src, Dst: dst, Bytes: 100},
			{Kind: datapath.FlowDrop, Reason: datapath.ReasonSpoof, Ifindex: 7, Proto: 17, Src: src, Dst: dst, Bytes: 100},
		}, []want{{2, 200, v1.FlowVerdict_FLOW_VERDICT_DROPPED}}},
	}
	tab := newFlowTable()
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			for _, r := range tt.records {
				tab.add(r)
			}
			got := tab.export("eu", "n1", who)
			if len(got) != len(tt.want) {
				t.Fatalf("got %d records %v, want %d", len(got), got, len(tt.want))
			}
			for i, w := range tt.want {
				g := got[i]
				if g.GetPackets() != w.packets || g.GetBytes() != w.bytes || g.GetVerdict() != w.verdict || g.GetContainer() != "api-1" {
					t.Fatalf("record %v, want %+v", g, w)
				}
			}
		})
	}
	if len(tab.flows) != 0 {
		t.Fatalf("ended and dropped flows kept: %v", tab.flows)
	}
}
