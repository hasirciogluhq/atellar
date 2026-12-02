package policy

import (
	"net/netip"
	"slices"
	"testing"

	"google.golang.org/protobuf/encoding/prototext"
	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

const (
	tcp   = v1.Protocol_PROTOCOL_TCP
	udp   = v1.Protocol_PROTOCOL_UDP
	every = v1.Protocol_PROTOCOL_UNSPECIFIED
)

func namespace(name string, typ v1.NetworkType, labels map[string]string) *v1.Namespace {
	return &v1.Namespace{Meta: &v1.Meta{Name: name, Labels: labels}, NetworkType: typ}
}

var namespaces = []*v1.Namespace{
	namespace("web", v1.NetworkType_NETWORK_TYPE_DEFAULT, map[string]string{"team": "a"}),
	namespace("db", v1.NetworkType_NETWORK_TYPE_DEFAULT, map[string]string{"team": "b"}),
	// Private, with labels that Default selectors would match.
	namespace("priv", v1.NetworkType_NETWORK_TYPE_PRIVATE, map[string]string{"team": "a"}),
}

func endpoint(ns, app, node, v4, v6 string) Endpoint {
	return Endpoint{Namespace: ns, Labels: map[string]string{"app": app}, Node: node,
		IPv4: netip.MustParseAddr(v4), IPv6: netip.MustParseAddr(v6)}
}

var endpoints = []Endpoint{
	endpoint("web", "web", "n1", "10.0.0.1", "fd00::1"),
	endpoint("web", "web", "n2", "10.0.0.2", "fd00::2"),
	endpoint("web", "api", "n1", "10.0.0.3", "fd00::3"),
	endpoint("db", "db", "n2", "10.0.1.1", "fd00:1::1"),
	endpoint("priv", "api", "n1", "10.0.0.9", "fd00::9"),
	endpoint("priv", "db", "n2", "10.0.0.8", "fd00::8"),
}

func policy(ns string, selector map[string]string) *v1.NetworkPolicy {
	return &v1.NetworkPolicy{Meta: &v1.Meta{Name: "p", Namespace: ns}, Selector: selector}
}

func ingress(p *v1.NetworkPolicy, rules ...*v1.PolicyRule) *v1.NetworkPolicy {
	p.RestrictIngress, p.Ingress = true, rules
	return p
}

func egress(p *v1.NetworkPolicy, rules ...*v1.PolicyRule) *v1.NetworkPolicy {
	p.RestrictEgress, p.Egress = true, rules
	return p
}

func app(name string) map[string]string { return map[string]string{"app": name} }

func e(src, dst string, protocol v1.Protocol, port int32) *v1.PolicyEntry {
	return &v1.PolicyEntry{Src: src, Dst: dst, Protocol: protocol, Port: port}
}

func TestCompile(t *testing.T) {
	apiFromTeamA := &v1.PolicyRule{
		Peers: []*v1.PolicyPeer{{NamespaceSelector: map[string]string{"team": "a"}, Selector: app("api")}},
		Ports: []*v1.PolicyPort{{Protocol: tcp, Port: 5432}},
	}
	tests := []struct {
		name     string
		node     string
		policies []*v1.NetworkPolicy
		want     *v1.PolicySet
	}{
		{name: "no policies", node: "n1", want: &v1.PolicySet{}},
		{
			name:     "ingress with namespace selector, source local",
			node:     "n1",
			policies: []*v1.NetworkPolicy{ingress(policy("db", app("db")), apiFromTeamA)},
			want: &v1.PolicySet{
				IngressRestricted: []string{"10.0.1.1", "fd00:1::1"},
				IngressAllow: []*v1.PolicyEntry{
					e("10.0.0.3", "10.0.1.1", tcp, 5432),
					e("fd00::3", "fd00:1::1", tcp, 5432),
				},
			},
		},
		{
			name:     "ingress entries only for sources local to the node",
			node:     "n2",
			policies: []*v1.NetworkPolicy{ingress(policy("db", app("db")), apiFromTeamA)},
			want:     &v1.PolicySet{IngressRestricted: []string{"10.0.1.1", "fd00:1::1"}},
		},
		{
			name: "egress to remote peers with port defaults",
			node: "n1",
			policies: []*v1.NetworkPolicy{egress(policy("web", app("api")), &v1.PolicyRule{
				Peers: []*v1.PolicyPeer{{NamespaceSelector: map[string]string{"team": "b"}}},
				Ports: []*v1.PolicyPort{{Protocol: udp, Port: 53}, {Port: 80}},
			})},
			want: &v1.PolicySet{
				EgressRestricted: []string{"10.0.0.3", "fd00::3"},
				EgressAllow: []*v1.PolicyEntry{
					e("10.0.0.3", "10.0.1.1", tcp, 80),
					e("10.0.0.3", "10.0.1.1", udp, 53),
					e("fd00::3", "fd00:1::1", tcp, 80),
					e("fd00::3", "fd00:1::1", udp, 53),
				},
			},
		},
		{
			name: "egress of remote containers is not enforced here",
			node: "n2",
			policies: []*v1.NetworkPolicy{egress(policy("web", app("api")), &v1.PolicyRule{
				Peers: []*v1.PolicyPeer{{NamespaceSelector: map[string]string{"team": "b"}}},
			})},
			want: &v1.PolicySet{},
		},
		{
			name: "label selector in the policy namespace, every protocol and port",
			node: "n1",
			policies: []*v1.NetworkPolicy{ingress(policy("web", app("web")), &v1.PolicyRule{
				Peers: []*v1.PolicyPeer{{Selector: app("api")}},
			})},
			want: &v1.PolicySet{
				IngressRestricted: []string{"10.0.0.1", "10.0.0.2", "fd00::1", "fd00::2"},
				IngressAllow: []*v1.PolicyEntry{
					e("10.0.0.3", "10.0.0.1", every, 0),
					e("10.0.0.3", "10.0.0.2", every, 0),
					e("fd00::3", "fd00::1", every, 0),
					e("fd00::3", "fd00::2", every, 0),
				},
			},
		},
		{
			name: "egress CIDR peers pair only with the same family",
			node: "n1",
			policies: []*v1.NetworkPolicy{egress(policy("web", app("web")), &v1.PolicyRule{
				Peers: []*v1.PolicyPeer{{Cidr: "10.1.2.3/8"}, {Cidr: "2001:db8::/32"}, {Cidr: "192.0.2.7/32"}, {Cidr: "bogus"}},
				Ports: []*v1.PolicyPort{{Protocol: tcp, Port: 443}},
			})},
			want: &v1.PolicySet{
				EgressRestricted: []string{"10.0.0.1", "fd00::1"},
				EgressAllow: []*v1.PolicyEntry{
					e("10.0.0.1", "10.0.0.0/8", tcp, 443),
					e("10.0.0.1", "192.0.2.7", tcp, 443),
					e("fd00::1", "2001:db8::/32", tcp, 443),
				},
			},
		},
		{
			name: "ingress CIDR peers apply on every node",
			node: "n3",
			policies: []*v1.NetworkPolicy{ingress(policy("db", nil), &v1.PolicyRule{
				Peers: []*v1.PolicyPeer{{Cidr: "203.0.113.0/24"}},
			})},
			want: &v1.PolicySet{
				IngressRestricted: []string{"10.0.1.1", "fd00:1::1"},
				IngressAllow:      []*v1.PolicyEntry{e("203.0.113.0/24", "10.0.1.1", every, 0)},
			},
		},
		{
			name: "rule without peers allows anywhere",
			node: "n2",
			policies: []*v1.NetworkPolicy{ingress(policy("db", nil), &v1.PolicyRule{
				Ports: []*v1.PolicyPort{{Protocol: tcp, Port: 5432}},
			})},
			want: &v1.PolicySet{
				IngressRestricted: []string{"10.0.1.1", "fd00:1::1"},
				IngressAllow: []*v1.PolicyEntry{
					e("0.0.0.0/0", "10.0.1.1", tcp, 5432),
					e("::/0", "fd00:1::1", tcp, 5432),
				},
			},
		},
		{
			name:     "empty selector and no rules deny everything",
			node:     "n1",
			policies: []*v1.NetworkPolicy{egress(ingress(policy("web", nil)))},
			want: &v1.PolicySet{
				EgressRestricted:  []string{"10.0.0.1", "10.0.0.3", "fd00::1", "fd00::3"},
				IngressRestricted: []string{"10.0.0.1", "10.0.0.2", "10.0.0.3", "fd00::1", "fd00::2", "fd00::3"},
			},
		},
		{
			name: "overlapping policies are merged and deduplicated",
			node: "n1",
			policies: []*v1.NetworkPolicy{
				ingress(policy("db", app("db")), apiFromTeamA),
				ingress(policy("db", nil), apiFromTeamA),
			},
			want: &v1.PolicySet{
				IngressRestricted: []string{"10.0.1.1", "fd00:1::1"},
				IngressAllow: []*v1.PolicyEntry{
					e("10.0.0.3", "10.0.1.1", tcp, 5432),
					e("fd00::3", "fd00:1::1", tcp, 5432),
				},
			},
		},
		{
			name: "rules without the restrict flag are ignored",
			node: "n1",
			policies: []*v1.NetworkPolicy{{
				Meta:    &v1.Meta{Namespace: "web"},
				Ingress: []*v1.PolicyRule{{}},
				Egress:  []*v1.PolicyRule{{}},
			}},
			want: &v1.PolicySet{},
		},
		{
			name: "private and unknown namespaces are ignored",
			node: "n1",
			policies: []*v1.NetworkPolicy{
				egress(ingress(policy("priv", nil))),
				egress(ingress(policy("gone", nil))),
			},
			want: &v1.PolicySet{},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := Compile(tt.policies, namespaces, endpoints).Node(tt.node)
			if !proto.Equal(got, tt.want) {
				t.Fatalf("got\n%s\nwant\n%s", prototext.Format(got), prototext.Format(tt.want))
			}
			// Input order must not change the output.
			reversed := Compile(reverse(tt.policies), reverse(namespaces), reverse(endpoints)).Node(tt.node)
			if !proto.Equal(reversed, got) {
				t.Fatalf("reversed input gave\n%s", prototext.Format(reversed))
			}
		})
	}
}

func TestCompileSingleFamily(t *testing.T) {
	eps := []Endpoint{
		{Namespace: "web", Node: "n1", IPv4: netip.MustParseAddr("10.0.0.1")},
		{Namespace: "web", Node: "n1", IPv6: netip.MustParseAddr("fd00::2")},
	}
	got := Compile([]*v1.NetworkPolicy{egress(policy("web", nil), &v1.PolicyRule{Peers: []*v1.PolicyPeer{{}}})}, namespaces, eps).Node("n1")
	want := &v1.PolicySet{
		EgressRestricted: []string{"10.0.0.1", "fd00::2"},
		EgressAllow: []*v1.PolicyEntry{
			e("10.0.0.1", "10.0.0.1", every, 0),
			e("fd00::2", "fd00::2", every, 0),
		},
	}
	if !proto.Equal(got, want) {
		t.Fatalf("got\n%s\nwant\n%s", prototext.Format(got), prototext.Format(want))
	}
}

func reverse[T any](s []T) []T {
	r := slices.Clone(s)
	slices.Reverse(r)
	return r
}
