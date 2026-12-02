package endpoint

import (
	"bytes"
	"errors"
	"fmt"
	"io/fs"
	"net"
	"net/netip"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strconv"
	"strings"

	"github.com/vishvananda/netlink"
	"golang.org/x/sys/unix"

	"github.com/hasirciogluhq/atellar/internal/network/datapath"
)

const (
	tableBase = 1000
	// The kernel adds the l3mdev rule at 1000 with the first VRF. The zone
	// fwmark rules (replies of internet egress) follow it, then the local
	// table, moved from 0 so that host addresses never capture traffic of a
	// domain whose addresses overlap them.
	markRulePref  = 1001
	localRulePref = 1002
	// unreachableMetric is the lowest route priority.
	unreachableMetric = 4278198272
	netnsDir          = "/run/netns"
)

var (
	gateway4 = net.IPv4(169, 254, 1, 1).To4()
	gateway6 = net.ParseIP("fe80::1")
	families = []int{netlink.FAMILY_V4, netlink.FAMILY_V6}
)

func table(zone uint16) int { return tableBase + int(zone) }

// EnsureDomain creates or updates a routing domain; repeating it is harmless.
// With Egress the domain's default routes are copies of the host's, so call
// it again when those change.
func EnsureDomain(d Domain) (Links, error) {
	if d.Zone == 0 {
		return Links{}, errors.New("endpoint: zone 0 is reserved")
	}
	if err := hostSettings(); err != nil {
		return Links{}, fmt.Errorf("host settings: %w", err)
	}
	t := table(d.Zone)
	// A VRF's table cannot change: a domain whose zone changed gets a new VRF.
	if l, err := netlink.LinkByName(vrfName(d.ID)); err == nil {
		if v, ok := l.(*netlink.Vrf); !ok || int(v.Table) != t {
			if err := removeVRF(l); err != nil {
				return Links{}, err
			}
		}
	}
	vrf, err := ensureLink(&netlink.Vrf{LinkAttrs: attrs(vrfName(d.ID), 0, nil, 0), Table: uint32(t)})
	if err != nil {
		return Links{}, err
	}
	// Decapsulated packets of at most MTU re-enter through atl-tx, and host
	// sockets sending through it must see the container MTU.
	tx, err := ensureLink(&netlink.Dummy{LinkAttrs: attrs(txName(d.ID), MTU, datapath.HostMAC, vrf.Attrs().Index)})
	if err != nil {
		return Links{}, err
	}
	for _, a := range []netip.Addr{DNS4, DNS6} {
		if err := netlink.AddrReplace(vrf, address(a)); err != nil {
			return Links{}, fmt.Errorf("DNS address on %s: %w", vrfName(d.ID), err)
		}
	}
	for _, family := range families {
		unreachable := &netlink.Route{Table: t, Dst: defaultDst(family), Type: unix.RTN_UNREACHABLE, Priority: unreachableMetric}
		if err := netlink.RouteReplace(unreachable); err != nil {
			return Links{}, fmt.Errorf("unreachable default in table %d: %w", t, err)
		}
		mark := rule(family, t, markRulePref)
		mark.Mark, mark.Mask = uint32(d.Zone), new(uint32(0xffff))
		if err := addRule(mark); err != nil {
			return Links{}, err
		}
		if err := setEgress(t, family, d.Egress); err != nil {
			return Links{}, fmt.Errorf("egress in table %d: %w", t, err)
		}
	}
	return Links{VRF: vrf.Attrs().Index, Tx: tx.Attrs().Index}, nil
}

// hostSettings enables forwarding, lets host sockets not bound to a VRF
// accept connections from every VRF (the DNS server), and moves the local
// table rule after the l3mdev rule. Interfaces accepting router
// advertisements keep accepting them with forwarding on, so the host keeps its
// SLAAC default route.
func hostSettings() error {
	ras, err := filepath.Glob("/proc/sys/net/ipv6/conf/*/accept_ra")
	if err != nil {
		return err
	}
	for _, p := range ras {
		if v, err := os.ReadFile(p); err == nil && strings.TrimSpace(string(v)) == "1" {
			if err := os.WriteFile(p, []byte("2"), 0); err != nil {
				return err
			}
		}
	}
	for _, s := range []string{"ipv4/ip_forward", "ipv6/conf/all/forwarding", "ipv4/tcp_l3mdev_accept", "ipv4/udp_l3mdev_accept"} {
		if err := sysctl(s, "1"); err != nil {
			return err
		}
	}
	for _, family := range families {
		if err := addRule(rule(family, unix.RT_TABLE_LOCAL, localRulePref)); err != nil {
			return err
		}
		if err := netlink.RuleDel(rule(family, unix.RT_TABLE_LOCAL, 0)); err != nil && !errors.Is(err, unix.ENOENT) {
			return fmt.Errorf("delete local rule 0: %w", err)
		}
	}
	return nil
}

// setEgress makes the unicast default routes of table t copies of the main
// table's, or removes them.
func setEgress(t, family int, on bool) error {
	var want []netlink.Route
	if on {
		main, err := netlink.RouteListFiltered(family, &netlink.Route{Table: unix.RT_TABLE_MAIN}, netlink.RT_FILTER_TABLE)
		if err != nil {
			return err
		}
		for _, r := range main {
			if !isDefault(r) || r.Type != unix.RTN_UNICAST {
				continue
			}
			// Without the preferred source, which is no address of the VRF,
			// and without state flags the kernel refuses on input.
			c := netlink.Route{Table: t, Dst: defaultDst(family), Gw: r.Gw, Via: r.Via, LinkIndex: r.LinkIndex,
				Priority: r.Priority, Flags: r.Flags & unix.RTNH_F_ONLINK}
			for _, nh := range r.MultiPath {
				nh.Flags &= unix.RTNH_F_ONLINK
				c.MultiPath = append(c.MultiPath, nh)
			}
			want = append(want, c)
		}
	}
	have, err := netlink.RouteListFiltered(family, &netlink.Route{Table: t}, netlink.RT_FILTER_TABLE)
	if err != nil {
		return err
	}
	for _, r := range have {
		stale := isDefault(r) && r.Type == unix.RTN_UNICAST &&
			!slices.ContainsFunc(want, func(w netlink.Route) bool { return w.Priority == r.Priority })
		if stale {
			if err := netlink.RouteDel(&r); err != nil {
				return err
			}
		}
	}
	for i := range want {
		if err := netlink.RouteReplace(&want[i]); err != nil {
			return err
		}
	}
	return nil
}

// SetRemote sets the remote prefixes of a domain: routes to its atl-tx device,
// whose to_remote program finds the node hosting each destination. Prefixes
// not listed are removed. More specific routes of local containers win.
func SetRemote(domain uint32, prefixes []netip.Prefix) error {
	t, err := domainTable(domain)
	if err != nil {
		return err
	}
	tx, err := netlink.LinkByName(txName(domain))
	if err != nil {
		return fmt.Errorf("domain %d: %w", domain, err)
	}
	want := map[netip.Prefix]bool{}
	for _, p := range prefixes {
		want[p.Masked()] = true
	}
	// The kernel's own routes on atl-tx (IPv6 link-local, multicast) are not ours.
	filter := &netlink.Route{Table: t, LinkIndex: tx.Attrs().Index, Protocol: unix.RTPROT_STATIC}
	have, err := netlink.RouteListFiltered(netlink.FAMILY_ALL, filter, netlink.RT_FILTER_TABLE|netlink.RT_FILTER_OIF|netlink.RT_FILTER_PROTOCOL)
	if err != nil {
		return err
	}
	for _, r := range have {
		if p := prefix(r.Dst); want[p] {
			delete(want, p)
			continue
		}
		if err := netlink.RouteDel(&r); err != nil {
			return err
		}
	}
	for p := range want {
		r := &netlink.Route{Table: t, LinkIndex: tx.Attrs().Index, Dst: ipNet(p), Scope: netlink.SCOPE_LINK, Protocol: unix.RTPROT_STATIC}
		if err := netlink.RouteReplace(r); err != nil {
			return fmt.Errorf("route %s in table %d: %w", p, t, err)
		}
	}
	return nil
}

// RemoveDomain deletes a routing domain; deleting a missing one is fine.
func RemoveDomain(id uint32) error {
	l, err := netlink.LinkByName(vrfName(id))
	switch {
	case err == nil:
		err = removeVRF(l)
	case notFound(err):
		err = nil
	}
	if err != nil {
		return err
	}
	return deleteLink(txName(id))
}

// removeVRF deletes a VRF device with the routes and rules of its table.
func removeVRF(l netlink.Link) error {
	if err := netlink.LinkDel(l); err != nil {
		return fmt.Errorf("delete %s: %w", l.Attrs().Name, err)
	}
	v, ok := l.(*netlink.Vrf)
	if !ok {
		return nil
	}
	t := int(v.Table)
	routes, err := netlink.RouteListFiltered(netlink.FAMILY_ALL, &netlink.Route{Table: t}, netlink.RT_FILTER_TABLE)
	if err != nil {
		return err
	}
	for _, r := range routes {
		if err := netlink.RouteDel(&r); err != nil && !errors.Is(err, unix.ESRCH) {
			return err
		}
	}
	rules, err := netlink.RuleListFiltered(netlink.FAMILY_ALL, &netlink.Rule{Table: t}, netlink.RT_FILTER_TABLE)
	if err != nil {
		return err
	}
	for _, r := range rules {
		if err := netlink.RuleDel(&r); err != nil {
			return err
		}
	}
	return nil
}

// AddContainer creates or updates the interface of a container and returns
// the index of its host veth; repeating it is harmless. The domain must exist.
func AddContainer(c Container) (int, error) {
	if !c.IPv4.Is4() || !c.IPv6.Is6() || c.IPv6.Is4In6() {
		return 0, fmt.Errorf("endpoint: container %s needs an IPv4 and an IPv6 address", c.HostName)
	}
	vrf, err := netlink.LinkByName(vrfName(c.Domain))
	if err != nil {
		return 0, fmt.Errorf("domain %d: %w", c.Domain, err)
	}
	t, err := domainTable(c.Domain)
	if err != nil {
		return 0, err
	}
	// A host veth whose peer is not eth0 of this namespace (the namespace
	// was replaced) is created again.
	if host, err := netlink.LinkByName(c.HostName); err == nil {
		peer := 0
		err := inNetNS(c.NetNS, func() error {
			if l, err := netlink.LinkByName("eth0"); err == nil {
				peer = l.Attrs().ParentIndex
			}
			return nil
		})
		if err != nil {
			return 0, err
		}
		if peer != host.Attrs().Index {
			if err := netlink.LinkDel(host); err != nil {
				return 0, err
			}
		}
	}
	ns, err := os.Open(c.NetNS)
	if err != nil {
		return 0, err
	}
	defer ns.Close()
	mac := MAC(c.IPv4)
	host, err := ensureLink(&netlink.Veth{
		LinkAttrs:        attrs(c.HostName, MTU, datapath.HostMAC, vrf.Attrs().Index),
		PeerName:         "eth0",
		PeerHardwareAddr: mac,
		PeerMTU:          MTU,
		PeerTxQLen:       -1,
		PeerNamespace:    netlink.NsFd(ns.Fd()),
	})
	if err != nil {
		return 0, err
	}
	if err := inNetNS(c.NetNS, func() error { return configureContainer(c, mac) }); err != nil {
		return 0, fmt.Errorf("container side of %s: %w", c.HostName, err)
	}
	idx := host.Attrs().Index
	for _, a := range []netip.Addr{c.IPv4, c.IPv6} {
		r := &netlink.Route{Table: t, LinkIndex: idx, Dst: ipNet(netip.PrefixFrom(a, a.BitLen())), Scope: netlink.SCOPE_LINK}
		if err := netlink.RouteReplace(r); err != nil {
			return 0, fmt.Errorf("route to %s: %w", a, err)
		}
		if err := setNeigh(idx, a.AsSlice(), mac); err != nil {
			return 0, err
		}
	}
	return idx, nil
}

// configureContainer runs in the container's network namespace.
func configureContainer(c Container, mac net.HardwareAddr) error {
	for _, s := range []string{"accept_ra", "autoconf"} {
		if err := sysctl("ipv6/conf/eth0/"+s, "0"); err != nil {
			return err
		}
	}
	lo, err := netlink.LinkByName("lo")
	if err != nil {
		return err
	}
	if err := netlink.LinkSetUp(lo); err != nil {
		return err
	}
	eth0, err := netlink.LinkByName("eth0")
	if err != nil {
		return err
	}
	if err := setLink(eth0, &netlink.LinkAttrs{MTU: MTU, HardwareAddr: mac}); err != nil {
		return err
	}
	for _, a := range []netip.Addr{c.IPv4, c.IPv6} {
		if err := netlink.AddrReplace(eth0, address(a)); err != nil {
			return fmt.Errorf("address %s: %w", a, err)
		}
	}
	idx := eth0.Attrs().Index
	for _, gw := range []net.IP{gateway4, gateway6} {
		if err := setNeigh(idx, gw, datapath.HostMAC); err != nil {
			return err
		}
		family := netlink.FAMILY_V6
		if gw.To4() != nil {
			family = netlink.FAMILY_V4
		}
		r := &netlink.Route{LinkIndex: idx, Dst: defaultDst(family), Gw: gw, Flags: int(netlink.FLAG_ONLINK)}
		if err := netlink.RouteReplace(r); err != nil {
			return fmt.Errorf("default route via %s: %w", gw, err)
		}
	}
	return nil
}

// RemoveContainer deletes the interface of a container; deleting a missing
// one is fine.
func RemoveContainer(hostName string) error {
	return deleteLink(hostName)
}

// List returns the routing domains present on the node with their zones, and
// the host veths, so the agent can recover the zones and remove what it no
// longer knows after a restart. A domain whose VRF is gone (only atl-tx is
// left) has zone 0.
func List() (zones map[uint32]uint16, veths []string, err error) {
	links, err := netlink.LinkList()
	if err != nil {
		return nil, nil, err
	}
	zones = map[uint32]uint16{}
	for _, l := range links {
		name := l.Attrs().Name
		if l.Type() == "veth" && strings.HasPrefix(name, "atl") {
			veths = append(veths, name)
			continue
		}
		vrf, isVRF := l.(*netlink.Vrf)
		id, ok := strings.CutPrefix(name, "atl-vrf")
		if !ok {
			id, ok = strings.CutPrefix(name, "atl-tx")
		}
		n, err := strconv.ParseUint(id, 10, 32)
		if !ok || err != nil {
			continue
		}
		if isVRF {
			zones[uint32(n)] = uint16(int(vrf.Table) - tableBase)
		} else if _, seen := zones[uint32(n)]; !seen {
			zones[uint32(n)] = 0
		}
	}
	return zones, veths, nil
}

// NewNetNS creates a persistent network namespace bound at /run/netns/<name>
// and returns its path; an existing one is kept.
func NewNetNS(name string) (string, error) {
	path := filepath.Join(netnsDir, name)
	if isNetNS(path) {
		return path, nil
	}
	if err := shareNetnsDir(); err != nil {
		return "", fmt.Errorf("%s: %w", netnsDir, err)
	}
	f, err := os.OpenFile(path, os.O_CREATE|os.O_RDONLY, 0o444)
	if err != nil {
		return "", err
	}
	f.Close()
	err = inThread(func() error {
		if err := unix.Unshare(unix.CLONE_NEWNET); err != nil {
			return err
		}
		return unix.Mount("/proc/thread-self/ns/net", path, "", unix.MS_BIND, "")
	})
	if err != nil {
		os.Remove(path)
		return "", fmt.Errorf("netns %s: %w", name, err)
	}
	return path, nil
}

// DeleteNetNS removes a namespace created by NewNetNS; deleting a missing one
// is fine. The namespace lives on while processes still use it.
func DeleteNetNS(name string) error {
	path := filepath.Join(netnsDir, name)
	if err := unix.Unmount(path, unix.MNT_DETACH); err != nil && !errors.Is(err, unix.EINVAL) && !errors.Is(err, unix.ENOENT) {
		return fmt.Errorf("netns %s: %w", name, err)
	}
	if err := os.Remove(path); err != nil && !errors.Is(err, fs.ErrNotExist) {
		return err
	}
	return nil
}

// shareNetnsDir makes /run/netns a shared mount, like iproute2 does, so an
// unmount reaches copies of it in other mount namespaces (containers) and
// does not keep deleted namespaces alive.
func shareNetnsDir() error {
	if err := os.MkdirAll(netnsDir, 0o755); err != nil {
		return err
	}
	err := unix.Mount("", netnsDir, "none", unix.MS_SHARED|unix.MS_REC, "")
	if errors.Is(err, unix.EINVAL) { // not a mount point yet
		if err := unix.Mount(netnsDir, netnsDir, "none", unix.MS_BIND|unix.MS_REC, ""); err != nil {
			return err
		}
		err = unix.Mount("", netnsDir, "none", unix.MS_SHARED|unix.MS_REC, "")
	}
	return err
}

func isNetNS(path string) bool {
	var st unix.Statfs_t
	return unix.Statfs(path, &st) == nil && st.Type == unix.NSFS_MAGIC
}

// inThread runs fn on an OS thread that is discarded afterwards, so
// namespace changes made by fn never reach other goroutines.
func inThread(fn func() error) error {
	errc := make(chan error, 1)
	go func() {
		runtime.LockOSThread() // never unlocked: the thread exits with the goroutine
		errc <- fn()
	}()
	return <-errc
}

// inNetNS runs fn in the network namespace at path.
func inNetNS(path string, fn func() error) error {
	return inThread(func() error {
		fd, err := unix.Open(path, unix.O_RDONLY|unix.O_CLOEXEC, 0)
		if err != nil {
			return err
		}
		defer unix.Close(fd)
		if err := unix.Setns(fd, unix.CLONE_NEWNET); err != nil {
			return fmt.Errorf("enter %s: %w", path, err)
		}
		return fn()
	})
}

// ensureLink creates l unless a link with its name exists, then sets the
// attributes that may differ on an existing one and brings it up.
func ensureLink(l netlink.Link) (netlink.Link, error) {
	want := l.Attrs()
	cur, err := netlink.LinkByName(want.Name)
	if notFound(err) {
		if err = netlink.LinkAdd(l); err == nil {
			cur, err = netlink.LinkByName(want.Name)
		}
	}
	if err != nil {
		return nil, fmt.Errorf("link %s: %w", want.Name, err)
	}
	if cur.Type() != l.Type() {
		return nil, fmt.Errorf("link %s is a %s, not a %s", want.Name, cur.Type(), l.Type())
	}
	return cur, setLink(cur, want)
}

func setLink(cur netlink.Link, want *netlink.LinkAttrs) error {
	have := cur.Attrs()
	var err error
	if want.MTU != 0 && have.MTU != want.MTU {
		err = netlink.LinkSetMTU(cur, want.MTU)
	}
	if err == nil && want.HardwareAddr != nil && !bytes.Equal(have.HardwareAddr, want.HardwareAddr) {
		err = netlink.LinkSetHardwareAddr(cur, want.HardwareAddr)
	}
	if err == nil && want.MasterIndex != 0 && have.MasterIndex != want.MasterIndex {
		err = netlink.LinkSetMasterByIndex(cur, want.MasterIndex)
	}
	if err == nil {
		err = netlink.LinkSetUp(cur)
	}
	if err != nil {
		return fmt.Errorf("link %s: %w", have.Name, err)
	}
	return nil
}

func attrs(name string, mtu int, mac net.HardwareAddr, master int) netlink.LinkAttrs {
	a := netlink.NewLinkAttrs()
	a.Name, a.MTU, a.HardwareAddr, a.MasterIndex = name, mtu, mac, master
	return a
}

func deleteLink(name string) error {
	l, err := netlink.LinkByName(name)
	if notFound(err) {
		return nil
	}
	if err == nil {
		err = netlink.LinkDel(l)
	}
	if err != nil {
		return fmt.Errorf("delete %s: %w", name, err)
	}
	return nil
}

func notFound(err error) bool {
	var nf netlink.LinkNotFoundError
	return errors.As(err, &nf)
}

func domainTable(domain uint32) (int, error) {
	l, err := netlink.LinkByName(vrfName(domain))
	if err != nil {
		return 0, fmt.Errorf("domain %d: %w", domain, err)
	}
	v, ok := l.(*netlink.Vrf)
	if !ok {
		return 0, fmt.Errorf("%s is not a VRF", vrfName(domain))
	}
	return int(v.Table), nil
}

func rule(family, table, pref int) *netlink.Rule {
	r := netlink.NewRule()
	r.Family, r.Table, r.Priority = family, table, pref
	return r
}

func addRule(r *netlink.Rule) error {
	if err := netlink.RuleAdd(r); err != nil && !errors.Is(err, unix.EEXIST) {
		return fmt.Errorf("rule %s: %w", r, err)
	}
	return nil
}

func setNeigh(link int, ip net.IP, mac net.HardwareAddr) error {
	family := netlink.FAMILY_V6
	if ip.To4() != nil {
		family = netlink.FAMILY_V4
	}
	n := &netlink.Neigh{LinkIndex: link, Family: family, IP: ip, HardwareAddr: mac, State: netlink.NUD_PERMANENT}
	if err := netlink.NeighSet(n); err != nil {
		return fmt.Errorf("neighbor %s: %w", ip, err)
	}
	return nil
}

func address(a netip.Addr) *netlink.Addr {
	return &netlink.Addr{IPNet: ipNet(netip.PrefixFrom(a, a.BitLen())), Flags: unix.IFA_F_NODAD}
}

func sysctl(name, value string) error {
	return os.WriteFile("/proc/sys/net/"+name, []byte(value), 0)
}

func defaultDst(family int) *net.IPNet {
	if family == netlink.FAMILY_V6 {
		return &net.IPNet{IP: net.IPv6zero, Mask: net.CIDRMask(0, 128)}
	}
	return &net.IPNet{IP: net.IPv4zero.To4(), Mask: net.CIDRMask(0, 32)}
}

func isDefault(r netlink.Route) bool {
	if r.Dst == nil {
		return true
	}
	ones, _ := r.Dst.Mask.Size()
	return ones == 0
}

func ipNet(p netip.Prefix) *net.IPNet {
	return &net.IPNet{IP: p.Addr().AsSlice(), Mask: net.CIDRMask(p.Bits(), p.Addr().BitLen())}
}

func prefix(n *net.IPNet) netip.Prefix {
	if n == nil {
		return netip.Prefix{}
	}
	a, _ := netip.AddrFromSlice(n.IP)
	ones, _ := n.Mask.Size()
	return netip.PrefixFrom(a.Unmap(), ones)
}
