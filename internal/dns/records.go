package dns

import (
	"net/netip"
	"strings"

	"github.com/miekg/dns"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/stream"
)

// ttl is short: records follow containers that come and go.
const ttl = 5

// records is an immutable index of the Manager's namespaces and DNS
// records; a change builds a new one.
type records struct {
	namespaces map[string]*v1.Namespace // by name
	ids        map[uint32]*v1.Namespace
	names      map[nameKey]*entry
}

type nameKey struct {
	namespaceID uint32
	name        string // lowercase
}

type entry struct {
	ipv4, ipv6 []netip.Addr
}

// index builds records from the mirrored "namespaces" and "dns_records".
func index(items map[string]*v1.Resource) *records {
	r := &records{namespaces: map[string]*v1.Namespace{}, ids: map[uint32]*v1.Namespace{}, names: map[nameKey]*entry{}}
	for _, item := range items {
		switch m := stream.Unwrap(item).(type) {
		case *v1.Namespace:
			r.namespaces[strings.ToLower(m.GetMeta().GetName())] = m
			r.ids[m.GetNamespaceId()] = m
		case *v1.DNSRecord:
			r.names[nameKey{m.GetNamespaceId(), strings.ToLower(m.GetName())}] = &entry{ipv4: addrs(m.GetIpv4()), ipv6: addrs(m.GetIpv6())}
		}
	}
	return r
}

// addrs parses addresses, skipping empty ones (a container without an
// address yet).
func addrs(list []string) []netip.Addr {
	var out []netip.Addr
	for _, s := range list {
		if a, err := netip.ParseAddr(s); err == nil {
			out = append(out, a.Unmap())
		}
	}
	return out
}

// relative returns name (a query name) relative to domain (lowercase,
// fully qualified), lowercase; "" is the domain itself. ok is false for
// names outside the domain.
func relative(domain, name string) (rel string, ok bool) {
	name = strings.ToLower(dns.Fqdn(name))
	if name == domain {
		return "", true
	}
	return strings.CutSuffix(name, "."+domain)
}

// lookup resolves a name relative to the cluster domain for a container of
// namespace asker: "<name>" in the asker's namespace, "<name>.<namespace>"
// in its own or, between Default namespaces, another namespace. ok false
// is NXDOMAIN; a nil entry with ok true is a name that exists without
// addresses: the domain itself and namespaces, so resolvers that cut at
// NXDOMAIN (RFC 8020) still find the names below them.
func (r *records) lookup(asker uint32, name string) (e *entry, ok bool) {
	if name == "" {
		return nil, true
	}
	labels := strings.Split(name, ".")
	switch len(labels) {
	case 1:
		if e := r.names[nameKey{asker, name}]; e != nil {
			return e, true
		}
		_, ok := r.visible(asker, name)
		return nil, ok
	case 2:
		ns, ok := r.visible(asker, labels[1])
		if !ok {
			return nil, false
		}
		e := r.names[nameKey{ns, labels[0]}]
		return e, e != nil
	}
	return nil, false
}

// visible returns the ID of the namespace called name if the asker may
// resolve names in it: its own namespace, or any Default namespace when
// the asker's is Default too. Private namespaces never see each other.
func (r *records) visible(asker uint32, name string) (uint32, bool) {
	target, own := r.namespaces[name], r.ids[asker]
	if target == nil || own == nil {
		return 0, false
	}
	id := target.GetNamespaceId()
	return id, id == asker || (isDefault(own) && isDefault(target))
}

func isDefault(ns *v1.Namespace) bool {
	return ns.GetNetworkType() == v1.NetworkType_NETWORK_TYPE_DEFAULT
}

// answers are e's records of the question's type; other types get none
// (NODATA).
func answers(q dns.Question, e *entry) []dns.RR {
	if e == nil {
		return nil
	}
	hdr := dns.RR_Header{Name: q.Name, Rrtype: q.Qtype, Class: dns.ClassINET, Ttl: ttl}
	var out []dns.RR
	switch q.Qtype {
	case dns.TypeA:
		for _, a := range e.ipv4 {
			if a.Is4() {
				out = append(out, &dns.A{Hdr: hdr, A: a.AsSlice()})
			}
		}
	case dns.TypeAAAA:
		for _, a := range e.ipv6 {
			if a.Is6() {
				out = append(out, &dns.AAAA{Hdr: hdr, AAAA: a.AsSlice()})
			}
		}
	}
	return out
}
