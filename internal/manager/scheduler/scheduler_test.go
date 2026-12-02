package scheduler

import (
	"testing"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

func TestPick(t *testing.T) {
	gvisor := v1.RuntimeClass_RUNTIME_CLASS_GVISOR
	nodes := []Node{
		{Name: "a", FreeCPU: 1000, FreeMemory: 1 << 30, Labels: map[string]string{"zone": "x"}},
		{Name: "b", FreeCPU: 4000, FreeMemory: 4 << 30, RuntimeClasses: []v1.RuntimeClass{gvisor}},
		{Name: "c", FreeCPU: 4000, FreeMemory: 4 << 30, Labels: map[string]string{"zone": "x"}},
	}
	tests := []struct {
		name string
		req  Request
		want string
	}{
		{"most free memory, then name", Request{}, "b"},
		{"selector", Request{NodeSelector: map[string]string{"zone": "x"}}, "c"},
		{"spread beats free memory", Request{Siblings: map[string]int{"b": 1, "c": 1}}, "a"},
		{"cpu does not fit", Request{CPU: 2000, NodeSelector: map[string]string{"zone": "x"}}, "c"},
		{"runtime class", Request{RuntimeClass: gvisor}, "b"},
		{"nothing fits", Request{Memory: 8 << 30}, ""},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			i, err := Pick(nodes, tt.req)
			got := ""
			if err == nil {
				got = nodes[i].Name
			}
			if got != tt.want {
				t.Fatalf("Pick = %q (%v), want %q", got, err, tt.want)
			}
		})
	}
}
