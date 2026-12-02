package endpoint_test

import (
	"bytes"
	"net"
	"net/netip"
	"slices"
	"strings"
	"testing"

	"github.com/vishvananda/netlink"
	"golang.org/x/sys/unix"

	"github.com/hasirciogluhq/atellar/internal/network/datapath"
	"github.com/hasirciogluhq/atellar/internal/network/endpoint"
	"github.com/hasirciogluhq/atellar/internal/network/endpoint/endpointtest"
)

func must(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

func link(t *testing.T, name string) netlink.Link {
	t.Helper()
	l, err := netlink.LinkByName(name)
	must(t, err)
	return l
}

// tableRoutes returns the routes of a table as "type dst gw dev" strings.
func tableRoutes(t *testing.T, table int) []string {
	t.Helper()
	routes, err := netlink.RouteListFiltered(netlink.FAMILY_ALL, &netlink.Route{Table: table}, netlink.RT_FILTER_TABLE)
	must(t, err)
	var out []string
	for _, r := range routes {
		s := r.Dst.String()
		if r.Type == unix.RTN_UNREACHABLE {
			s = "unreachable " + s
		}
		if r.Gw != nil {
			s += " via " + r.Gw.String()
		}
		out = append(out, s)
	}
	return out
}

func rules(t *testing.T, family int) []netlink.Rule {
	t.Helper()
	r, err := netlink.RuleList(family)
	must(t, err)
	return r
}

func TestDomain(t *testing.T) {
	endpointtest.Node(t)
	up := &netlink.Dummy{LinkAttrs: netlink.LinkAttrs{Name: "up0"}}
	must(t, netlink.LinkAdd(up))
	must(t, netlink.LinkSetUp(up))
	for _, a := range []string{"192.0.2.1/24", "fd99::1/64"} {
		addr, _ := netlink.ParseAddr(a)
		addr.Flags = unix.IFA_F_NODAD
		must(t, netlink.AddrAdd(up, addr))
	}
	for _, gw := range []string{"192.0.2.254", "fd99::fe"} {
		must(t, netlink.RouteAdd(&netlink.Route{LinkIndex: up.Index, Gw: net.ParseIP(gw)}))
	}

	d := endpoint.Domain{ID: 7, Zone: 3, Egress: true}
	links, err := endpoint.EnsureDomain(d)
	must(t, err)
	again, err := endpoint.EnsureDomain(d)
	must(t, err)
	if again != links {
		t.Fatalf("second EnsureDomain: %+v, first %+v", again, links)
	}
	vrf := link(t, "atl-vrf7").(*netlink.Vrf)
	tx := link(t, "atl-tx7")
	if vrf.Table != 1003 || vrf.Index != links.VRF || tx.Attrs().Index != links.Tx {
		t.Fatalf("vrf %+v tx %+v, links %+v", vrf.Attrs(), tx.Attrs(), links)
	}
	if a := tx.Attrs(); a.MasterIndex != vrf.Index || a.MTU != endpoint.MTU || !bytes.Equal(a.HardwareAddr, datapath.HostMAC) || a.Flags&net.FlagUp == 0 {
		t.Fatalf("atl-tx7: %+v", a)
	}
	addrs, err := netlink.AddrList(vrf, netlink.FAMILY_ALL)
	must(t, err)
	var got []string
	for _, a := range addrs {
		got = append(got, a.IPNet.String())
	}
	for _, want := range []string{"169.254.1.53/32", "fd00:a7e1::53/128"} {
		if !slices.Contains(got, want) {
			t.Errorf("addresses of atl-vrf7 %v lack %s", got, want)
		}
	}
	routes := tableRoutes(t, 1003)
	for _, want := range []string{"unreachable 0.0.0.0/0", "unreachable ::/0", "0.0.0.0/0 via 192.0.2.254", "::/0 via fd99::fe"} {
		if !slices.Contains(routes, want) {
			t.Errorf("table 1003 %v lacks %q", routes, want)
		}
	}
	for _, family := range []int{netlink.FAMILY_V4, netlink.FAMILY_V6} {
		var mark, local, local0 bool
		for _, r := range rules(t, family) {
			mark = mark || r.Table == 1003 && r.Mark == 3 && r.Mask != nil && *r.Mask == 0xffff && r.Priority == 1001
			local = local || r.Table == unix.RT_TABLE_LOCAL && r.Priority == 1002
			local0 = local0 || r.Table == unix.RT_TABLE_LOCAL && r.Priority == 0
		}
		if !mark || !local || local0 {
			t.Errorf("family %d rules: mark %v, local at 1002 %v, local at 0 %v", family, mark, local, local0)
		}
	}

	// Egress off keeps only the unreachable defaults.
	d.Egress = false
	_, err = endpoint.EnsureDomain(d)
	must(t, err)
	if routes := tableRoutes(t, 1003); slices.Contains(routes, "0.0.0.0/0 via 192.0.2.254") || slices.Contains(routes, "::/0 via fd99::fe") {
		t.Errorf("egress routes left after disabling egress: %v", routes)
	}

	// Remote prefixes are declarative.
	must(t, endpoint.SetRemote(7, []netip.Prefix{netip.MustParsePrefix("10.9.0.0/16"), netip.MustParsePrefix("fd09::/48")}))
	must(t, endpoint.SetRemote(7, []netip.Prefix{netip.MustParsePrefix("10.9.0.0/16")}))
	routes = tableRoutes(t, 1003)
	if !slices.Contains(routes, "10.9.0.0/16") || slices.Contains(routes, "fd09::/48") {
		t.Errorf("table 1003 after SetRemote: %v", routes)
	}

	// A new zone moves the domain to a new table and drops the old one.
	d.Zone = 4
	_, err = endpoint.EnsureDomain(d)
	must(t, err)
	if v := link(t, "atl-vrf7").(*netlink.Vrf); v.Table != 1004 || len(tableRoutes(t, 1003)) != 0 {
		t.Errorf("after zone change: table %d, old table %v", v.Table, tableRoutes(t, 1003))
	}

	zones, veths, err := endpoint.List()
	must(t, err)
	if len(zones) != 1 || zones[7] != 4 || len(veths) != 0 {
		t.Errorf("List = %v %v", zones, veths)
	}

	must(t, endpoint.RemoveDomain(7))
	must(t, endpoint.RemoveDomain(7))
	if _, err := netlink.LinkByName("atl-tx7"); err == nil {
		t.Error("atl-tx7 left")
	}
	if r := tableRoutes(t, 1004); len(r) != 0 {
		t.Errorf("table 1004 left: %v", r)
	}
	for _, family := range []int{netlink.FAMILY_V4, netlink.FAMILY_V6} {
		for _, r := range rules(t, family) {
			if r.Table == 1004 {
				t.Errorf("rule left: %v", r)
			}
		}
	}
}

func TestContainers(t *testing.T) {
	node := endpointtest.Node(t)
	for _, d := range []endpoint.Domain{{ID: datapath.DefaultDomain, Zone: 1}, {ID: 100, Zone: 5}, {ID: 200, Zone: 6}} {
		_, err := endpoint.EnsureDomain(d)
		must(t, err)
	}
	// The node owns 10.0.0.3 itself: domains with that address must not be
	// captured by the host.
	up := &netlink.Dummy{LinkAttrs: netlink.LinkAttrs{Name: "up0"}}
	must(t, netlink.LinkAdd(up))
	must(t, netlink.LinkSetUp(up))
	addr, _ := netlink.ParseAddr("10.0.0.3/32")
	must(t, netlink.AddrAdd(up, addr))
	endpointtest.Echo(t, node, "node", ":7")

	// Three domains with the same addresses.
	ns := map[string]string{}
	for _, c := range []struct {
		name   string
		domain uint32
		v4, v6 string
	}{
		{"atla1", datapath.DefaultDomain, "10.0.0.2", "fd10::2"},
		{"atla2", datapath.DefaultDomain, "10.0.0.3", "fd10::3"},
		{"atlp1", 100, "10.0.0.2", "fd10::2"},
		{"atlp2", 100, "10.0.0.3", "fd10::3"},
		{"atlq1", 200, "10.0.0.2", "fd10::2"},
		{"atlq2", 200, "10.0.0.3", "fd10::3"},
	} {
		var idx int
		ns[c.name], idx = endpointtest.Container(t, c.name, c.domain, c.v4, c.v6)
		again, err := endpoint.AddContainer(endpoint.Container{HostName: c.name, NetNS: ns[c.name], Domain: c.domain,
			IPv4: netip.MustParseAddr(c.v4), IPv6: netip.MustParseAddr(c.v6)})
		must(t, err)
		if again != idx {
			t.Fatalf("second AddContainer of %s: ifindex %d, first %d", c.name, again, idx)
		}
		endpointtest.Echo(t, ns[c.name], c.name, ":7")
	}

	host := link(t, "atlp1").Attrs()
	if host.MTU != endpoint.MTU || !bytes.Equal(host.HardwareAddr, datapath.HostMAC) || host.MasterIndex != link(t, "atl-vrf100").Attrs().Index {
		t.Errorf("host veth: %+v", host)
	}
	must(t, endpointtest.Do(ns["atlp1"], func() error {
		eth0, err := netlink.LinkByName("eth0")
		if err == nil && (eth0.Attrs().MTU != endpoint.MTU || eth0.Attrs().HardwareAddr.String() != "02:a7:0a:00:00:02") {
			t.Errorf("eth0: %+v", eth0.Attrs())
		}
		return err
	}))

	for _, tc := range []struct {
		from, to, want string
	}{
		{"atla1", "10.0.0.3:7", "atla2 10.0.0.2"},
		{"atla1", "[fd10::3]:7", "atla2 [fd10::2]"},
		{"atlp1", "10.0.0.3:7", "atlp2 10.0.0.2"},
		{"atlp1", "[fd10::3]:7", "atlp2 [fd10::2]"},
		{"atlq1", "10.0.0.3:7", "atlq2 10.0.0.2"},
		{"atlq2", "[fd10::2]:7", "atlq1 [fd10::3]"},
		{"atlp1", "10.0.0.9:7", ""},  // nothing there, no way out
		{"atlp1", "192.0.2.1:7", ""}, // no route to host networks
	} {
		answer, _, _ := endpointtest.Ask(t, ns[tc.from], 0, tc.to)
		if tc.want == "" && answer != "" || !strings.HasPrefix(answer, tc.want) {
			t.Errorf("%s -> %s: answer %q, want %q", tc.from, tc.to, answer, tc.want)
		}
	}

	// A host socket bound to a VRF reaches the domain's containers, and
	// containers reach host sockets through the DNS address.
	for _, tc := range []struct{ vrf, to, want string }{
		{"atl-vrf100", "10.0.0.3:7", "atlp2 169.254.1.53"},
		{"atl-vrf200", "[fd10::3]:7", "atlq2 [fd00:a7e1::53]"},
	} {
		if got := endpointtest.AskVRF(t, tc.vrf, tc.to); !strings.HasPrefix(got, tc.want) {
			t.Errorf("bound to %s -> %s: %q, want %q", tc.vrf, tc.to, got, tc.want)
		}
	}
	endpointtest.ServeTCP(t, node, 5353)
	for _, to := range []string{"169.254.1.53:5353", "[fd00:a7e1::53]:5353"} {
		if !endpointtest.DialTCP(t, ns["atlq1"], to) {
			t.Errorf("container cannot reach the node at %s", to)
		}
	}

	zones, veths, err := endpoint.List()
	must(t, err)
	slices.Sort(veths)
	if len(zones) != 3 || zones[1] != 1 || zones[100] != 5 || zones[200] != 6 ||
		!slices.Equal(veths, []string{"atla1", "atla2", "atlp1", "atlp2", "atlq1", "atlq2"}) {
		t.Errorf("List = %v %v", zones, veths)
	}

	must(t, endpoint.RemoveContainer("atla2"))
	must(t, endpoint.RemoveContainer("atla2"))
	if answer, _, ok := endpointtest.Ask(t, ns["atla1"], 0, "10.0.0.3:7"); ok {
		t.Errorf("removed container answered: %q", answer)
	}
	if r := tableRoutes(t, 1001); slices.Contains(r, "10.0.0.3/32") {
		t.Errorf("route to removed container left: %v", r)
	}
}
