package ingress

import (
	"net/http"
	"net/http/httptest"
	"testing"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

func TestServeHTTP(t *testing.T) {
	s := &server{log: discard}
	s.table.Store(tableOf(t, stream.Wrap(&v1.AcmeChallenge{Token: "tok-1", KeyAuthorization: "tok-1.thumb", Host: "example.com"})))
	for _, tc := range []struct {
		name, host, target string
		status             int
		location, body     string
	}{
		{"challenge", "example.com", "/.well-known/acme-challenge/tok-1", http.StatusOK, "", "tok-1.thumb"},
		{"challenge on any host", "other.com", "/.well-known/acme-challenge/tok-1", http.StatusOK, "", "tok-1.thumb"},
		{"unknown token", "example.com", "/.well-known/acme-challenge/nope", http.StatusNotFound, "", ""},
		{"redirect", "example.com", "/a/b?q=1", http.StatusPermanentRedirect, "https://example.com/a/b?q=1", ""},
		{"redirect drops port", "example.com:80", "/", http.StatusPermanentRedirect, "https://example.com/", ""},
		{"redirect ipv6", "[2001:db8::1]:80", "/x", http.StatusPermanentRedirect, "https://[2001:db8::1]/x", ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := httptest.NewRequest(http.MethodGet, tc.target, nil)
			r.Host = tc.host
			w := httptest.NewRecorder()
			s.serveHTTP(w, r)
			if w.Code != tc.status || w.Header().Get("Location") != tc.location {
				t.Fatalf("got %d %q, want %d %q", w.Code, w.Header().Get("Location"), tc.status, tc.location)
			}
			if tc.body != "" && w.Body.String() != tc.body {
				t.Fatalf("body %q, want %q", w.Body.String(), tc.body)
			}
		})
	}
}
