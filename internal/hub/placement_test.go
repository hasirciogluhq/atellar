package hub

import (
	"slices"
	"testing"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

func info(name string, connected bool, free int64, labels map[string]string) clusterInfo {
	return clusterInfo{
		cluster: &v1.Cluster{Meta: &v1.Meta{Name: name, Labels: labels}, Status: &v1.ClusterStatus{Connected: connected}},
		free:    free,
	}
}

func TestPickCluster(t *testing.T) {
	eu := map[string]string{"region": "eu"}
	clusters := []clusterInfo{
		info("a", true, 1000, eu),
		info("b", true, 3000, eu),
		info("c", false, 9000, eu),
		info("d", true, 5000, map[string]string{"region": "us"}),
	}
	tests := []struct {
		name     string
		selector map[string]string
		want     string
		err      bool
	}{
		{"most free in region", eu, "b", false},
		{"no selector", nil, "d", false},
		{"no match", map[string]string{"region": "ap"}, "", true},
		{"skips disconnected", map[string]string{"region": "eu"}, "b", false},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got, err := pickCluster(clusters, tt.selector)
			if (err != nil) != tt.err || got != tt.want {
				t.Fatalf("pickCluster = %q, %v; want %q", got, err, tt.want)
			}
		})
	}
	if got := matchingClusters(clusters, eu); !slices.Equal(got, []string{"a", "b", "c"}) {
		t.Fatalf("matchingClusters = %v", got)
	}
}
