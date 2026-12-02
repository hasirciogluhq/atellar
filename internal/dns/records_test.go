package dns

import (
	"net/netip"
	"slices"
	"testing"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

const (
	nsA  = 10 // Default
	nsB  = 11 // Default
	nsP1 = 20 // Private
	nsP2 = 21 // Private
)

// testItems are mirrored items: namespaces a, b (Default), p1, p2 (Private)
// with a record "web" each, plus records "API" in a and "empty" in b.
func testItems() map[string]*v1.Resource {
	items := map[string]*v1.Resource{}
	ns := func(name string, id uint32, t v1.NetworkType) {
		n := &v1.Namespace{Meta: &v1.Meta{Name: name}, NamespaceId: id, NetworkType: t}
		items[stream.ObjectKey("namespaces", n)] = stream.Wrap(n)
	}
	rec := func(ns string, id uint32, name string, v4, v6 []string) {
		items[stream.Key("dns_records", ns+"/"+name)] = stream.Wrap(&v1.DNSRecord{Namespace: ns, NamespaceId: id, Name: name, Ipv4: v4, Ipv6: v6})
	}
	ns("a", nsA, v1.NetworkType_NETWORK_TYPE_DEFAULT)
	ns("b", nsB, v1.NetworkType_NETWORK_TYPE_DEFAULT)
	ns("p1", nsP1, v1.NetworkType_NETWORK_TYPE_PRIVATE)
	ns("p2", nsP2, v1.NetworkType_NETWORK_TYPE_PRIVATE)
	rec("a", nsA, "web", []string{"192.0.2.10"}, []string{"2001:db8::10"})
	rec("b", nsB, "web", []string{"192.0.2.11"}, []string{"2001:db8::11"})
	rec("p1", nsP1, "web", []string{"192.0.2.20"}, []string{"2001:db8::20"})
	rec("p2", nsP2, "web", []string{"192.0.2.21"}, []string{"2001:db8::21"})
	rec("a", nsA, "API", []string{"192.0.2.12", "", "192.0.2.13"}, []string{""})
	rec("b", nsB, "empty", nil, nil)
	return items
}

func TestRelative(t *testing.T) {
	const domain = "atellar.internal."
	tests := []struct {
		name, rel string
		ok        bool
	}{
		{"atellar.internal.", "", true},
		{"Web.Atellar.Internal.", "web", true},
		{"web.b.atellar.internal", "web.b", true},
		{"example.com.", "", false},
		{"xatellar.internal.", "", false},
		{"internal.", "", false},
	}
	for _, tt := range tests {
		rel, ok := relative(domain, tt.name)
		if ok != tt.ok || (ok && rel != tt.rel) {
			t.Errorf("relative(%q) = %q, %v; want %q, %v", tt.name, rel, ok, tt.rel, tt.ok)
		}
	}
}

func TestLookup(t *testing.T) {
	r := index(testItems())
	tests := []struct {
		desc  string
		asker uint32
		name  string
		ok    bool
		ipv4  []string
	}{
		{"same namespace", nsA, "web", true, []string{"192.0.2.10"}},
		{"same name, other namespace", nsB, "web", true, []string{"192.0.2.11"}},
		{"private namespaces with the same name", nsP1, "web", true, []string{"192.0.2.20"}},
		{"private namespaces with the same name", nsP2, "web", true, []string{"192.0.2.21"}},
		{"empty addresses skipped", nsA, "api", true, []string{"192.0.2.12", "192.0.2.13"}},
		{"name without addresses", nsB, "empty", true, nil},
		{"unknown name", nsA, "db", false, nil},
		{"name of another namespace", nsA, "empty", false, nil},
		{"domain itself", nsP1, "", true, nil},
		{"Default to Default", nsA, "web.b", true, []string{"192.0.2.11"}},
		{"own namespace by name", nsA, "web.a", true, []string{"192.0.2.10"}},
		{"own Private namespace by name", nsP1, "web.p1", true, []string{"192.0.2.20"}},
		{"Default to Private", nsA, "web.p1", false, nil},
		{"Private to Default", nsP1, "web.a", false, nil},
		{"Private to Private", nsP1, "web.p2", false, nil},
		{"unknown namespace", nsA, "web.c", false, nil},
		{"unknown name in Default namespace", nsA, "db.b", false, nil},
		{"visible namespace exists", nsA, "b", true, nil},
		{"invisible namespace", nsP1, "a", false, nil},
		{"too many labels", nsA, "x.web.b", false, nil},
		{"asker namespace unknown to the index", 99, "web.a", false, nil},
	}
	for _, tt := range tests {
		e, ok := r.lookup(tt.asker, tt.name)
		var got []string
		if e != nil {
			for _, a := range e.ipv4 {
				got = append(got, a.String())
			}
		}
		if ok != tt.ok || !slices.Equal(got, tt.ipv4) {
			t.Errorf("%s: lookup(%d, %q) = %v, %v; want %v, %v", tt.desc, tt.asker, tt.name, got, ok, tt.ipv4, tt.ok)
		}
	}
	if e, _ := r.lookup(nsA, "api"); len(e.ipv6) != 0 {
		t.Errorf("empty IPv6 address kept: %v", e.ipv6)
	}
	if e, _ := r.lookup(nsA, "web"); !slices.Equal(e.ipv6, []netip.Addr{netip.MustParseAddr("2001:db8::10")}) {
		t.Errorf("web IPv6 = %v", e.ipv6)
	}
}
