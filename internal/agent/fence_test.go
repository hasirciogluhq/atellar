package agent

import (
	"testing"
	"time"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

func TestFence(t *testing.T) {
	up, down := &v1.PeerState{Up: true}, &v1.PeerState{}
	t0 := time.Unix(1000, 0)
	tests := []struct {
		name      string
		managerUp bool
		peers     []*v1.PeerState
		after     time.Duration
		want      bool
	}{
		{"manager up", true, []*v1.PeerState{down, down}, 10 * time.Minute, false},
		{"manager down, peers up", false, []*v1.PeerState{up, up, down}, 10 * time.Minute, false},
		{"cut off, not long enough", false, []*v1.PeerState{up, down, down}, 3 * time.Minute, false},
		{"cut off", false, []*v1.PeerState{up, down, down}, 5 * time.Minute, true},
		{"half the peers is no majority", false, []*v1.PeerState{up, down}, 5 * time.Minute, true},
		{"single node never fences", false, nil, time.Hour, false},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			f := &fence{managerSeen: t0, quorumSeen: t0}
			for d := time.Duration(0); d <= tt.after; d += 30 * time.Second {
				f.observe(t0.Add(d), tt.managerUp, tt.peers)
			}
			if got := f.fenced(t0.Add(tt.after)); got != tt.want {
				t.Fatalf("fenced = %v, want %v", got, tt.want)
			}
		})
	}
}
