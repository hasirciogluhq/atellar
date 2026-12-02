package cron

import (
	"testing"
	"time"
)

func TestNext(t *testing.T) {
	at := func(s string) time.Time {
		v, err := time.Parse("2006-01-02 15:04", s)
		if err != nil {
			t.Fatal(err)
		}
		return v
	}
	tests := []struct {
		expr, from, want string
	}{
		{"* * * * *", "2026-01-01 10:00", "2026-01-01 10:01"},
		{"*/15 * * * *", "2026-01-01 10:07", "2026-01-01 10:15"},
		{"0 3 * * *", "2026-01-01 10:00", "2026-01-02 03:00"},
		{"30 8 1 * *", "2026-01-15 00:00", "2026-02-01 08:30"},
		{"0 0 * * 0", "2026-01-01 00:00", "2026-01-04 00:00"},  // Sunday
		{"0 0 * * 7", "2026-01-01 00:00", "2026-01-04 00:00"},  // 7 = Sunday
		{"0 0 13 * 5", "2026-01-01 00:00", "2026-01-02 00:00"}, // either day field
		{"0 9-17/4 * * 1-5", "2026-01-02 14:00", "2026-01-02 17:00"},
		{"0 9-17/4 * * 1-5", "2026-01-02 17:00", "2026-01-05 09:00"},
		{"5,10 * * * *", "2026-01-01 10:05", "2026-01-01 10:10"},
		{"0 0 29 2 *", "2026-03-01 00:00", "2028-02-29 00:00"},
	}
	for _, tt := range tests {
		s, err := Parse(tt.expr)
		if err != nil {
			t.Fatalf("Parse(%q): %v", tt.expr, err)
		}
		if got := s.Next(at(tt.from)); !got.Equal(at(tt.want)) {
			t.Errorf("%q from %s = %s, want %s", tt.expr, tt.from, got.Format("2006-01-02 15:04"), tt.want)
		}
	}
	if s, _ := Parse("0 0 30 2 *"); !s.Next(at("2026-01-01 00:00")).IsZero() {
		t.Error("February 30 should never run")
	}
}

func TestParseErrors(t *testing.T) {
	for _, expr := range []string{"", "* * * *", "60 * * * *", "* 24 * * *", "* * 0 * *", "* * * 13 *", "* * * * 8", "*/0 * * * *", "a * * * *", "5-1 * * * *"} {
		if _, err := Parse(expr); err == nil {
			t.Errorf("Parse(%q) accepted", expr)
		}
	}
}
