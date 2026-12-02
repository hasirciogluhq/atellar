package nft_test

import (
	"encoding/binary"
	"net"
	"net/netip"
	"os"
	"slices"
	"strconv"
	"strings"
	"testing"

	"github.com/google/nftables"
	"github.com/google/nftables/expr"
	"github.com/vishvananda/netlink"
	"golang.org/x/sys/unix"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/network/datapath"
	"github.com/hasirciogluhq/atellar/internal/network/endpoint"
	"github.com/hasirciogluhq/atellar/internal/network/endpoint/endpointtest"
	"github.com/hasirciogluhq/atellar/internal/network/nft"
)

// The tests build a node with endpoint and check behavior end to end. The
// node runs with strict reverse path filtering to show the design works
// with it.

func must(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

type ctr struct {
	name   string
	domain uint32
	v4, v6 string
}

// node sets up the test node with domains and containers and returns its
// namespace and the containers' namespaces.
func node(t *testing.T, domains []endpoint.Domain, containers []ctr) (string, map[string]string) {
	t.Helper()
	host := endpointtest.Node(t)
	for _, f := range []string{"all", "default"} {
		must(t, os.WriteFile("/proc/sys/net/ipv4/conf/"+f+"/rp_filter", []byte("1"), 0))
	}
	zones := map[uint32]uint16{}
	for _, d := range domains {
		_, err := endpoint.EnsureDomain(d)
		must(t, err)
		zones[d.ID] = d.Zone
	}
	ns, marks := map[string]string{}, map[string]uint16{}
	for _, ct := range containers {
		ns[ct.name], _ = endpointtest.Container(t, ct.name, ct.domain, ct.v4, ct.v6)
		endpointtest.Echo(t, ns[ct.name], ct.name, ":7")
		marks[ct.name] = zones[ct.domain]
	}
	markZones(t, marks)
	t.Cleanup(func() { nft.Delete() })
	return host, ns
}

// internet connects the node through uplink up0 (192.0.2.1, 2001:db8::1)
// to a namespace answering on 198.51.100.1 and 2001:db8:5::1, and returns it.
func internet(t *testing.T) string {
	t.Helper()
	inet := endpointtest.NetNS(t, "inet")
	f, err := os.Open(inet)
	must(t, err)
	defer f.Close()
	must(t, netlink.LinkAdd(&netlink.Veth{LinkAttrs: netlink.LinkAttrs{Name: "up0"}, PeerName: "eth0", PeerNamespace: netlink.NsFd(f.Fd())}))
	setup := func(name string, addrs []string) error {
		l, err := netlink.LinkByName(name)
		if err != nil {
			return err
		}
		for _, a := range addrs {
			addr, _ := netlink.ParseAddr(a)
			addr.Flags = unix.IFA_F_NODAD
			if err := netlink.AddrAdd(l, addr); err != nil {
				return err
			}
		}
		return netlink.LinkSetUp(l)
	}
	must(t, setup("up0", []string{"192.0.2.1/24", "2001:db8::1/64"}))
	for _, gw := range []string{"192.0.2.254", "2001:db8::fe"} {
		must(t, netlink.RouteAdd(&netlink.Route{LinkIndex: link(t, "up0"), Gw: net.ParseIP(gw)}))
	}
	must(t, endpointtest.Do(inet, func() error {
		if err := setup("eth0", []string{"192.0.2.254/24", "2001:db8::fe/64"}); err != nil {
			return err
		}
		return setup("lo", []string{"198.51.100.1/32", "2001:db8:5::1/128"})
	}))
	// Unconnected sockets answer from the primary address: one per address.
	endpointtest.Echo(t, inet, "inet", "198.51.100.1:7")
	endpointtest.Echo(t, inet, "inet", "[2001:db8:5::1]:7")
	return inet
}

func link(t *testing.T, name string) int {
	t.Helper()
	l, err := netlink.LinkByName(name)
	must(t, err)
	return l.Attrs().Index
}

// ask checks that from asks addr and the answer starts with want; an empty
// want expects no answer.
func ask(t *testing.T, ns map[string]string, from, addr, want string) {
	t.Helper()
	answer, _, _ := endpointtest.Ask(t, ns[from], 0, addr)
	if want == "" && answer != "" || !strings.HasPrefix(answer, want) {
		t.Errorf("%s -> %s: answer %q, want %q", from, addr, answer, want)
	}
}

func TestEgress(t *testing.T) {
	_, ns := node(t, []endpoint.Domain{{ID: 100, Zone: 5, Egress: true}, {ID: 200, Zone: 6, Egress: true}}, nil)
	// Domains created before the uplink copy no default route: create both
	// again once it exists, as the agent does when the host routes change.
	internet(t)
	for _, d := range []endpoint.Domain{{ID: 100, Zone: 5, Egress: true}, {ID: 200, Zone: 6, Egress: true}} {
		_, err := endpoint.EnsureDomain(d)
		must(t, err)
	}
	for _, c := range []ctr{{"atlp1", 100, "10.0.0.2", "fd10::2"}, {"atlq1", 200, "10.0.0.2", "fd10::2"}} {
		ns[c.name], _ = endpointtest.Container(t, c.name, c.domain, c.v4, c.v6)
	}
	markZones(t, map[string]uint16{"atlp1": 5, "atlq1": 6})
	zones := []nft.Zone{{Zone: 5, VRF: "atl-vrf100", Egress: true}, {Zone: 6, VRF: "atl-vrf200", Egress: true}}
	must(t, nft.Apply(nft.State{Zones: zones}))

	// Same address and port in two domains: masquerade keeps them apart.
	for _, tc := range []struct{ to, via string }{
		{"198.51.100.1:7", "inet 192.0.2.1:"},
		{"[2001:db8:5::1]:7", "inet [2001:db8::1]:"},
	} {
		p, _, _ := endpointtest.Ask(t, ns["atlp1"], 40000, tc.to)
		q, _, _ := endpointtest.Ask(t, ns["atlq1"], 40000, tc.to)
		if !strings.HasPrefix(p, tc.via) || !strings.HasPrefix(q, tc.via) || p == q {
			t.Errorf("-> %s: answers %q and %q, want distinct %q...", tc.to, p, q, tc.via)
		}
	}

	_, err := endpoint.EnsureDomain(endpoint.Domain{ID: 200, Zone: 6})
	must(t, err)
	zones[1].Egress = false
	must(t, nft.Apply(nft.State{Zones: zones}))
	ask(t, ns, "atlq1", "198.51.100.1:7", "")
	ask(t, ns, "atlp1", "198.51.100.1:7", "inet 192.0.2.1:")
}

// markZones gives the packets of each host veth its zone as mark, standing
// in for from_container.
func markZones(t *testing.T, zones map[string]uint16) {
	t.Helper()
	c, err := nftables.New()
	must(t, err)
	table := c.AddTable(&nftables.Table{Name: "atltest", Family: nftables.TableFamilyINet})
	chain := c.AddChain(&nftables.Chain{Name: "mark", Table: table, Type: nftables.ChainTypeFilter,
		Hooknum: nftables.ChainHookPrerouting, Priority: nftables.ChainPriorityRef(-350)})
	for name, zone := range zones {
		c.AddRule(&nftables.Rule{Table: table, Chain: chain, Exprs: []expr.Any{
			&expr.Meta{Key: expr.MetaKeyIIFNAME, Register: 1},
			&expr.Cmp{Op: expr.CmpOpEq, Register: 1, Data: []byte(name + "\x00")},
			&expr.Immediate{Register: 1, Data: binary.NativeEndian.AppendUint32(nil, uint32(zone))},
			&expr.Meta{Key: expr.MetaKeyMARK, SourceRegister: true, Register: 1},
		}})
	}
	must(t, c.Flush())
}

func TestZones(t *testing.T) {
	_, ns := node(t, []endpoint.Domain{{ID: 100, Zone: 5}, {ID: 200, Zone: 6}}, []ctr{
		{"atlp1", 100, "10.0.0.2", "fd10::2"}, {"atlp2", 100, "10.0.0.3", "fd10::3"},
		{"atlq1", 200, "10.0.0.2", "fd10::2"}, {"atlq2", 200, "10.0.0.3", "fd10::3"},
	})
	must(t, nft.Apply(nft.State{Zones: []nft.Zone{{Zone: 5, VRF: "atl-vrf100"}, {Zone: 6, VRF: "atl-vrf200"}}}))

	for _, c := range [][2]string{{"atlp1", "atlp2"}, {"atlq1", "atlq2"}} {
		answer, _, _ := endpointtest.Ask(t, ns[c[0]], 40001, "10.0.0.3:7")
		if !strings.HasPrefix(answer, c[1]+" 10.0.0.2:40001") {
			t.Errorf("%s -> %s: %q", c[0], c[1], answer)
		}
	}
	if got := endpointtest.AskVRF(t, "atl-vrf200", "10.0.0.3:7"); !strings.HasPrefix(got, "atlq2 169.254.1.53") {
		t.Errorf("host socket in atl-vrf200: %q", got)
	}

	flows, err := netlink.ConntrackTableList(netlink.ConntrackTable, netlink.FAMILY_V4)
	must(t, err)
	var zones []string
	for _, f := range flows {
		if f.Forward.DstIP.Equal(net.ParseIP("10.0.0.3")) {
			zones = append(zones, f.Forward.SrcIP.String()+" zone "+strconv.Itoa(int(f.Zone)))
		}
	}
	for _, want := range []string{"10.0.0.2 zone 5", "10.0.0.2 zone 6", "169.254.1.53 zone 6"} {
		if !slices.Contains(zones, want) {
			t.Errorf("conntrack %v lacks %q", zones, want)
		}
	}
}

func TestServices(t *testing.T) {
	_, ns := node(t, []endpoint.Domain{{ID: 100, Zone: 5, Egress: true}}, []ctr{
		{"atlp1", 100, "10.0.0.2", "fd10::2"}, {"atlp2", 100, "10.0.0.3", "fd10::3"},
	})
	endpointtest.Echo(t, ns["atlp2"], "second", ":8")
	ap := netip.MustParseAddrPort
	must(t, nft.Apply(nft.State{
		Zones: []nft.Zone{{Zone: 5, VRF: "atl-vrf100", Egress: true}},
		Services: []nft.Service{
			{Zone: 5, Proto: unix.IPPROTO_UDP, Addr: ap("10.96.0.10:80"), Backends: []netip.AddrPort{ap("10.0.0.3:7")}},
			{Zone: 5, Proto: unix.IPPROTO_UDP, Addr: ap("[fd96::10]:80"), Backends: []netip.AddrPort{ap("[fd10::3]:7")}},
			{Zone: 5, Proto: unix.IPPROTO_UDP, Addr: ap("10.96.0.11:80")},
			{Zone: 5, Proto: unix.IPPROTO_UDP, Addr: ap("10.96.0.12:80"), Backends: []netip.AddrPort{ap("10.0.0.3:7"), ap("10.0.0.3:8")}},
		},
	}))

	for _, tc := range []struct{ from, to, want string }{
		{"atlp1", "10.96.0.10:80", "atlp2 10.0.0.2:"},
		{"atlp1", "[fd96::10]:80", "atlp2 [fd10::2]:"},
		{"atlp2", "10.96.0.10:80", "atlp2 169.254.1.2:"},    // hairpin
		{"atlp2", "[fd96::10]:80", "atlp2 [fd00:a7e1::2]:"}, // hairpin
		{"atlp1", "10.96.0.11:80", ""},                      // no backends
		{"atlp1", "10.96.0.10:81", ""},                      // other port
	} {
		answer, from, _ := endpointtest.Ask(t, ns[tc.from], 0, tc.to)
		if tc.want == "" && answer != "" || !strings.HasPrefix(answer, tc.want) || answer != "" && from != tc.to {
			t.Errorf("%s -> %s: %q from %s, want %q", tc.from, tc.to, answer, from, tc.want)
		}
	}
	seen := map[string]bool{}
	for range 20 {
		answer, _, _ := endpointtest.Ask(t, ns["atlp1"], 0, "10.96.0.12:80")
		seen[strings.Fields(answer + " ")[0]] = true
	}
	if !seen["atlp2"] || !seen["second"] {
		t.Errorf("backends answering 10.96.0.12: %v", seen)
	}
}

func TestPolicy(t *testing.T) {
	host, ns := node(t, []endpoint.Domain{{ID: datapath.DefaultDomain, Zone: 1}}, []ctr{
		{"atld1", 1, "10.1.0.2", "fd11::2"}, {"atld2", 1, "10.1.0.3", "fd11::3"}, {"atld3", 1, "10.1.0.4", "fd11::4"},
	})
	for _, n := range []string{"atld1", "atld2", "atld3"} {
		endpointtest.Echo(t, ns[n], n, ":8")
	}
	endpointtest.ServeTCP(t, host, 5353)
	udp := v1.Protocol_PROTOCOL_UDP
	state := nft.State{
		Zones:       []nft.Zone{{Zone: 1, VRF: "atl-vrf1"}},
		DefaultZone: 1,
		Policy: &v1.PolicySet{
			// d2 and d3 have restricted egress, d3 may reach its /24 (/64).
			EgressRestricted: []string{"10.1.0.3", "10.1.0.4", "fd11::3", "fd11::4"},
			EgressAllow:      []*v1.PolicyEntry{{Src: "10.1.0.4", Dst: "10.1.0.0/24"}, {Src: "fd11::4", Dst: "fd11::/64"}},
			// d2 accepts only d1 on UDP 7.
			IngressRestricted: []string{"10.1.0.3", "fd11::3"},
			IngressAllow: []*v1.PolicyEntry{
				{Src: "10.1.0.2", Dst: "10.1.0.3", Protocol: udp, Port: 7},
				{Src: "fd11::2", Dst: "fd11::3", Protocol: udp, Port: 7},
			},
		},
	}
	must(t, nft.Apply(state))
	must(t, nft.Apply(state))

	for _, tc := range []struct{ from, to, want string }{
		{"atld1", "10.1.0.3:7", "atld2"}, // allowed; the reply passes although d2's egress is restricted
		{"atld1", "[fd11::3]:7", "atld2"},
		{"atld1", "10.1.0.3:8", ""}, // other port
		{"atld1", "[fd11::3]:8", ""},
		{"atld3", "10.1.0.3:7", ""}, // d2 does not accept d3
		{"atld3", "10.1.0.2:7", "atld1"},
		{"atld3", "[fd11::2]:7", "atld1"},
		{"atld2", "10.1.0.2:7", ""}, // d2 may not start connections
		{"atld2", "[fd11::2]:7", ""},
		{"atld1", "10.1.0.4:8", "atld3"},
	} {
		ask(t, ns, tc.from, tc.to, tc.want)
	}
	// The node stays reachable for restricted containers.
	for _, to := range []string{"169.254.1.53:5353", "[fd00:a7e1::53]:5353"} {
		if !endpointtest.DialTCP(t, ns["atld2"], to) {
			t.Errorf("atld2 cannot reach the node at %s", to)
		}
	}
	// A host socket in the Default VRF is never filtered.
	if got := endpointtest.AskVRF(t, "atl-vrf1", "10.1.0.3:8"); !strings.HasPrefix(got, "atld2") {
		t.Errorf("host socket -> d2: %q", got)
	}

	// The next Apply replaces the policy.
	state.Policy = nil
	must(t, nft.Apply(state))
	ask(t, ns, "atld2", "10.1.0.2:7", "atld1")
	ask(t, ns, "atld3", "10.1.0.3:8", "atld2")
}

func TestBackbone(t *testing.T) {
	host, _ := node(t, nil, nil)
	inet := internet(t)
	endpointtest.Echo(t, host, "encap", ":7472")
	endpointtest.Echo(t, host, "probe", ":7474")
	inetNS := map[string]string{"inet": inet}

	must(t, nft.Apply(nft.State{}))
	ask(t, inetNS, "inet", "192.0.2.1:7472", "")
	ask(t, inetNS, "inet", "192.0.2.1:7474", "probe")
	ask(t, inetNS, "inet", "[2001:db8::1]:7472", "")

	must(t, nft.Apply(nft.State{Backbone: []string{"atl-wg", "up0"}}))
	ask(t, inetNS, "inet", "192.0.2.1:7472", "encap")
	ask(t, inetNS, "inet", "[2001:db8::1]:7472", "encap")
}

func TestDelete(t *testing.T) {
	endpointtest.Node(t)
	must(t, nft.Delete())
	must(t, nft.Apply(nft.State{}))
	must(t, nft.Delete())
	must(t, nft.Delete())
	c, err := nftables.New()
	must(t, err)
	tables, err := c.ListTables()
	must(t, err)
	if len(tables) != 0 {
		t.Errorf("tables left: %v", tables)
	}
}
