package ingress

import (
	"testing"

	"golang.org/x/crypto/acme"
)

func TestPickChallenge(t *testing.T) {
	both := []*acme.Challenge{{Type: "dns-01"}, {Type: "tls-alpn-01"}, {Type: "http-01"}}
	for _, tc := range []struct {
		name    string
		chals   []*acme.Challenge
		attempt int
		want    string
	}{
		{"http-01 first", both, 0, "http-01"},
		{"tls-alpn-01 on retry", both, 1, "tls-alpn-01"},
		{"http-01 again", both, 2, "http-01"},
		{"only tls-alpn-01", []*acme.Challenge{{Type: "tls-alpn-01"}}, 0, "tls-alpn-01"},
		{"only dns-01", []*acme.Challenge{{Type: "dns-01"}}, 0, ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got := ""
			if c := pickChallenge(tc.chals, tc.attempt); c != nil {
				got = c.Type
			}
			if got != tc.want {
				t.Fatalf("got %q, want %q", got, tc.want)
			}
		})
	}
}
