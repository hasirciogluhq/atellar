package auth

import (
	"testing"
	"time"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

func TestSignVerify(t *testing.T) {
	key, other := []byte("k1"), []byte("k2")
	now := time.Unix(1_700_000_000, 0)
	tok := Sign(key, v1.SubjectType_SUBJECT_TYPE_NODE, "n1", "eu", now)
	tests := []struct {
		name  string
		key   []byte
		token string
		at    time.Time
		ok    bool
	}{
		{"valid", key, tok, now, true},
		{"wrong key", other, tok, now, false},
		{"expired", key, tok, now.Add(KeyTTL), false},
		{"tampered", key, tok[:len(tok)-2] + "AA", now, false},
		{"not signed", key, NewSecret(), now, false},
		{"garbage", key, "atl.x", now, false},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			c, err := Verify(tt.key, tt.token, tt.at)
			if (err == nil) != tt.ok {
				t.Fatalf("Verify err = %v, want ok=%v", err, tt.ok)
			}
			if tt.ok && (c.Name != "n1" || c.Cluster != "eu" || c.Type != v1.SubjectType_SUBJECT_TYPE_NODE) {
				t.Fatalf("claims = %+v", c)
			}
		})
	}
	now2 := now.Add(time.Hour)
	if WorkloadToken(key, "dns", "eu", now) != WorkloadToken(key, "dns", "eu", now2) {
		t.Fatal("workload token changes within a period")
	}
	wc, err := Verify(key, WorkloadToken(key, "dns", "eu", now), now.Add(WorkloadPeriod))
	if err != nil || wc.Type != v1.SubjectType_SUBJECT_TYPE_WORKLOAD || wc.Name != "dns" {
		t.Fatalf("workload token one period later = %+v, %v", wc, err)
	}
	if !IsSigned(tok) || IsSigned(NewSecret()) {
		t.Fatal("IsSigned is wrong")
	}
}

func TestAllows(t *testing.T) {
	tests := []struct {
		scopes []string
		action Action
		want   bool
	}{
		{AdminScopes, "secrets.write", true},
		{[]string{"read"}, "deployments.read", true},
		{[]string{"read"}, "deployments.write", false},
		{[]string{"read"}, "secrets.read", false},
		{[]string{"workloads:write"}, "jobs.write", true},
		{[]string{"workloads:write"}, "jobs.read", true},
		{[]string{"workloads:read"}, "jobs.write", false},
		{[]string{"network:write"}, "ingresses.write", true},
		{[]string{"secrets:read"}, "secrets.read", true},
		{[]string{"configs:write"}, "configs.read", true},
		{AdminScopes, ManagerSync, false},
		{ManagerScopes, ManagerSync, true},
		{NodeScopes, ManagerSync, false},
		{AdminScopes, "unknown.read", false},
	}
	for _, tt := range tests {
		if got := Allows(tt.scopes, tt.action); got != tt.want {
			t.Errorf("Allows(%v, %s) = %v, want %v", tt.scopes, tt.action, got, tt.want)
		}
	}
}

func TestValidScope(t *testing.T) {
	for s, want := range map[string]bool{
		"admin": true, "read": true, "jobs:write": true, "workloads:read": true,
		"jobs:delete": false, "nope:read": false, "jobs": false,
	} {
		if got := ValidScope(s); got != want {
			t.Errorf("ValidScope(%q) = %v, want %v", s, got, want)
		}
	}
}

func TestShouldRenew(t *testing.T) {
	now := time.Now()
	if ShouldRenew(now.Add(KeyTTL), now) || !ShouldRenew(now.Add(KeyTTL/4), now) {
		t.Fatal("ShouldRenew is wrong")
	}
}
