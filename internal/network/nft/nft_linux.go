package nft

import (
	"bytes"
	"encoding/binary"
	"fmt"
	"net/netip"
	"slices"

	"github.com/google/nftables"
	"github.com/google/nftables/binaryutil"
	"github.com/google/nftables/expr"
	"github.com/mdlayher/netlink"
	"golang.org/x/sys/unix"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

const (
	tableName = "atellar"
	encapPort = 7472
	// metaSDIFName is NFT_META_SDIFNAME (kernel 5.5+), missing in x/sys: the
	// VRF slave a packet arrived on, while iifname is the VRF itself.
	metaSDIFName expr.MetaKey = 34
	ipsDstNAT                 = 0x20 // IPS_DST_NAT
)

var (
	hairpin4 = netip.MustParseAddr("169.254.1.2")
	hairpin6 = netip.MustParseAddr("fd00:a7e1::2")
)

// google/nftables sends NFTA_CT_DIRECTION only for address and port keys, so
// it cannot express `ct original zone set`. ctOriginalZone is emitted as
// `ct original saddr set`, which the kernel would refuse anyway, and send
// rewrites it in place into `ct original zone set` (same length: the u8
// direction keeps the 8-byte attribute size).
var (
	ctOriginalZone   = &expr.Ct{Key: expr.CtKeySRC, Register: reg32(0), SourceRegister: true}
	ctOriginalSaddr  = ctAttrs(unix.NFT_CT_SRC, []byte{0, 0, 0, 0})
	ctOriginalZoneNL = ctAttrs(unix.NFT_CT_ZONE, []byte{0})
)

func ctAttrs(key uint32, dir []byte) []byte {
	b, err := netlink.MarshalAttributes([]netlink.Attribute{
		{Type: unix.NFTA_CT_KEY, Data: binary.BigEndian.AppendUint32(nil, key)},
		{Type: unix.NFTA_CT_SREG, Data: binary.BigEndian.AppendUint32(nil, reg32(0))},
		{Type: unix.NFTA_CT_DIRECTION, Data: dir},
	})
	if err != nil {
		panic(err)
	}
	return b
}

// Apply replaces the content of the table with s in one transaction.
func Apply(s State) error {
	return send(func(c *nftables.Conn) error {
		t := resetTable(c)
		return (&builder{c: c, t: t}).build(s)
	})
}

// Delete removes the table; deleting a missing one is fine.
func Delete() error {
	return send(func(c *nftables.Conn) error {
		c.DelTable(resetTable(c))
		return nil
	})
}

// resetTable adds an empty table: adding first makes the delete succeed when
// there is none.
func resetTable(c *nftables.Conn) *nftables.Table {
	t := &nftables.Table{Name: tableName, Family: nftables.TableFamilyINet}
	c.AddTable(t)
	c.DelTable(t)
	return c.AddTable(t)
}

// send runs build and sends its batch, rewriting ctOriginalZone on the way.
func send(build func(*nftables.Conn) error) error {
	nl, err := netlink.Dial(unix.NETLINK_NETFILTER, nil)
	if err != nil {
		return fmt.Errorf("nftables: %w", err)
	}
	defer nl.Close()
	newRule := netlink.HeaderType(unix.NFNL_SUBSYS_NFTABLES<<8 | unix.NFT_MSG_NEWRULE)
	c, err := nftables.New(nftables.WithTestDial(func(req []netlink.Message) ([]netlink.Message, error) {
		if req == nil {
			return nl.Receive()
		}
		for i := range req {
			if req[i].Header.Type == newRule {
				req[i].Data = bytes.ReplaceAll(req[i].Data, ctOriginalSaddr, ctOriginalZoneNL)
			}
		}
		_, err := nl.SendMessages(req)
		return nil, err
	}))
	if err != nil {
		return err
	}
	if err := build(c); err != nil {
		return err
	}
	if err := c.Flush(); err != nil {
		return fmt.Errorf("nftables: %w", err)
	}
	return nil
}

type builder struct {
	c   *nftables.Conn
	t   *nftables.Table
	err error
}

func (b *builder) build(s State) error {
	var egressZones, vrfZones []nftables.SetElement
	for _, z := range s.Zones {
		if z.Egress {
			egressZones = append(egressZones, nftables.SetElement{Key: zoneKey(z.Zone)})
		}
		vrfZones = append(vrfZones, nftables.SetElement{Key: ifname(z.VRF), Val: zoneKey(z.Zone)})
	}
	egress := b.set(&nftables.Set{Name: "egress", KeyType: nftables.TypeMark, KeyByteOrder: binaryutil.NativeEndian}, egressZones)
	vrfZone := b.set(&nftables.Set{Name: "vrf_zone", KeyType: nftables.TypeIFName, KeyByteOrder: binaryutil.BigEndian, IsMap: true, DataType: nftables.TypeMark}, vrfZones)

	rawPre := b.chain("raw_pre", nftables.ChainTypeFilter, nftables.ChainHookPrerouting, nftables.ChainPriorityRaw)
	rawOut := b.chain("raw_out", nftables.ChainTypeFilter, nftables.ChainHookOutput, nftables.ChainPriorityRaw)
	manglePre := b.chain("mangle_pre", nftables.ChainTypeFilter, nftables.ChainHookPrerouting, nftables.ChainPriorityMangle)
	natPre := b.chain("nat_pre", nftables.ChainTypeNAT, nftables.ChainHookPrerouting, nftables.ChainPriorityNATDest)
	natPost := b.chain("nat_post", nftables.ChainTypeNAT, nftables.ChainHookPostrouting, nftables.ChainPriorityNATSource)
	forward := b.chain("forward", nftables.ChainTypeFilter, nftables.ChainHookForward, nftables.ChainPriorityFilter)
	input := b.chain("input", nftables.ChainTypeFilter, nftables.ChainHookInput, nftables.ChainPriorityFilter)

	svcAddrs := b.services(s.Services, natPre, natPost)

	// Zones: unmarked packets keep zone 0; Service addresses and everything
	// routed inside the domain (oif atl*, or local/no route: no oif) get a
	// zone in both directions; what leaves to the uplink of an egress domain
	// gets it on the original direction only.
	b.rule(rawPre, zone(reg32(0)), exprs{cmpEq(reg32(0), zoneKey(0)), verdict(expr.VerdictReturn)})
	for i, v6 := range []bool{false, true} {
		b.rule(rawPre, nfproto(v6), load(v6, fZone, fDst), exprs{lookup(svcAddrs[i]), ctZone(), verdict(expr.VerdictAccept)})
	}
	b.rule(rawPre, zone(reg32(0)), exprs{lookup(egress),
		&expr.Fib{Register: unix.NFT_REG_2, FlagDADDR: true, FlagMARK: true, ResultOIFNAME: true},
		cmpNeq(unix.NFT_REG_2, []byte("atl")), cmpNeq(unix.NFT_REG_2, []byte{0}),
		ctOriginalZone, verdict(expr.VerdictAccept)})
	b.rule(rawPre, zone(reg32(0)), exprs{ctZone()})
	b.rule(rawOut, exprs{
		&expr.Meta{Key: expr.MetaKeyOIFNAME, Register: unix.NFT_REG_1},
		&expr.Lookup{SourceRegister: unix.NFT_REG_1, DestRegister: reg32(0), IsDestRegSet: true, SetName: vrfZone.Name, SetID: vrfZone.ID},
		ctZone()})

	// Internet egress: masquerade, remember the zone, restore it on replies.
	b.rule(natPost, zone(reg32(0)), exprs{lookup(egress),
		&expr.Meta{Key: expr.MetaKeyOIFNAME, Register: unix.NFT_REG_2}, cmpNeq(unix.NFT_REG_2, []byte("atl")),
		&expr.Ct{Key: expr.CtKeyMARK, Register: reg32(0), SourceRegister: true}, &expr.Masq{}})
	b.rule(manglePre, exprs{
		&expr.Ct{Key: expr.CtKeyDIRECTION, Register: unix.NFT_REG_1}, cmpEq(unix.NFT_REG_1, []byte{1}), // reply
		&expr.Ct{Key: expr.CtKeyMARK, Register: unix.NFT_REG_1}, cmpNeq(unix.NFT_REG_1, native32(0)),
		&expr.Meta{Key: expr.MetaKeyMARK, Register: unix.NFT_REG_1, SourceRegister: true}})

	if err := b.policy(forward, s.DefaultZone, s.Policy); err != nil {
		return err
	}

	// Encapsulated packets only from backbone interfaces.
	var backbone []nftables.SetElement
	for _, name := range s.Backbone {
		backbone = append(backbone, nftables.SetElement{Key: ifname(name)})
	}
	bb := b.set(&nftables.Set{Name: "backbone", KeyType: nftables.TypeIFName, KeyByteOrder: binaryutil.BigEndian}, backbone)
	b.rule(input, exprs{
		l4proto(unix.NFT_REG_1), cmpEq(unix.NFT_REG_1, []byte{unix.IPPROTO_UDP}),
		dport(unix.NFT_REG_1), cmpEq(unix.NFT_REG_1, portKey(encapPort)[:2]),
		&expr.Meta{Key: expr.MetaKeyIIFNAME, Register: unix.NFT_REG_1},
		&expr.Lookup{SourceRegister: unix.NFT_REG_1, SetName: bb.Name, SetID: bb.ID, Invert: true},
		verdict(expr.VerdictDrop)})
	return b.err
}

// services adds the DNAT fallback and hairpin SNAT and returns the sets of
// zone . Service address for IPv4 and IPv6.
func (b *builder) services(services []Service, pre, post *nftables.Chain) [2]*nftables.Set {
	var addrSets [2]*nftables.Set
	for i, v6 := range []bool{false, true} {
		var targets, addrs, hairpins []nftables.SetElement
		for n, svc := range services {
			a := svc.Addr.Addr().Unmap()
			if a.Is6() != v6 {
				continue
			}
			key := slices.Concat(zoneKey(svc.Zone), a.AsSlice(), protoKey(svc.Proto), portKey(svc.Addr.Port()))
			target := &expr.Verdict{Kind: expr.VerdictDrop}
			if len(svc.Backends) > 0 {
				c := b.c.AddChain(&nftables.Chain{Name: fmt.Sprintf("svc%d", n), Table: b.t})
				target = &expr.Verdict{Kind: expr.VerdictGoto, Chain: c.Name}
				b.dnat(c, v6, svc.Backends)
				for _, be := range svc.Backends {
					ba := be.Addr().Unmap().AsSlice()
					hairpins = append(hairpins, nftables.SetElement{Key: slices.Concat(ba, ba)})
				}
			}
			targets = append(targets, nftables.SetElement{Key: key, VerdictData: target})
			addrs = append(addrs, nftables.SetElement{Key: slices.Concat(zoneKey(svc.Zone), a.AsSlice())})
		}
		fam := family(v6)
		vmap := b.set(&nftables.Set{Name: "svc" + fam, IsMap: true, Concatenation: true, DataType: nftables.TypeVerdict,
			KeyType: keyType(v6, fZone, fDst, fProto, fPort)}, targets)
		addrSets[i] = b.set(&nftables.Set{Name: "svc_addr" + fam, Concatenation: true, KeyType: keyType(v6, fZone, fDst)}, uniq(addrs))
		hp := b.set(&nftables.Set{Name: "hairpin" + fam, Concatenation: true, KeyType: keyType(v6, fSrc, fDst)}, uniq(hairpins))

		b.rule(pre, nfproto(v6), load(v6, fZone, fDst, fProto, fPort), exprs{
			&expr.Lookup{SourceRegister: reg32(0), DestRegister: unix.NFT_REG_VERDICT, IsDestRegSet: true, SetName: vmap.Name, SetID: vmap.ID}})
		// A container reaching itself through its Service: the reply must
		// come back through the host, so the source becomes the hairpin address.
		snat := hairpin4
		if v6 {
			snat = hairpin6
		}
		b.rule(post, nfproto(v6), exprs{
			&expr.Ct{Key: expr.CtKeySTATUS, Register: unix.NFT_REG_1},
			&expr.Bitwise{SourceRegister: unix.NFT_REG_1, DestRegister: unix.NFT_REG_1, Len: 4,
				Mask: native32(ipsDstNAT), Xor: native32(0)},
			cmpNeq(unix.NFT_REG_1, native32(0))},
			load(v6, fSrc, fDst), exprs{lookup(hp),
				&expr.Immediate{Register: unix.NFT_REG_1, Data: snat.AsSlice()},
				&expr.NAT{Type: expr.NATTypeSourceNAT, Family: natFamily(v6), RegAddrMin: unix.NFT_REG_1}})
	}
	return addrSets
}

// dnat fills a Service chain: a random backend.
func (b *builder) dnat(c *nftables.Chain, v6 bool, backends []netip.AddrPort) {
	var elems []nftables.SetElement
	for i, be := range backends {
		elems = append(elems, nftables.SetElement{Key: native32(uint32(i)),
			Val: slices.Concat(be.Addr().Unmap().AsSlice(), portKey(be.Port()))})
	}
	addrType := nftables.TypeIPAddr
	if v6 {
		addrType = nftables.TypeIP6Addr
	}
	m := b.set(&nftables.Set{Anonymous: true, Constant: true, IsMap: true, KeyType: nftables.TypeInteger,
		DataType: nftables.MustConcatSetType(addrType, nftables.TypeInetService)}, elems)
	// The backend address starts at reg32(4), its port follows it.
	b.rule(c, exprs{
		&expr.Numgen{Register: reg32(0), Modulus: uint32(len(backends)), Type: unix.NFT_NG_RANDOM},
		&expr.Lookup{SourceRegister: reg32(0), DestRegister: reg32(4), IsDestRegSet: true, SetName: m.Name, SetID: m.ID},
		&expr.NAT{Type: expr.NATTypeDestNAT, Family: natFamily(v6), RegAddrMin: reg32(4), RegProtoMin: reg32(4 + words(v6))}})
}

// policy enforces the PolicySet on new connections of the Default domain
// from local containers:
//
//	(src not in egress_restricted  or src . dst . proto . port in egress_allow)
//	and (dst not in ingress_restricted or ... in ingress_allow)
//
// The allow checks are chains that return on a match and drop otherwise, so a
// packet whose fields cannot be loaded is dropped too.
func (b *builder) policy(forward *nftables.Chain, defaultZone uint16, p *v1.PolicySet) error {
	if defaultZone == 0 || p == nil {
		return nil
	}
	egress4, egress6, err := compileAllow(p.GetEgressAllow())
	if err != nil {
		return err
	}
	ingress4, ingress6, err := compileAllow(p.GetIngressAllow())
	if err != nil {
		return err
	}
	egressR4, egressR6, err := addresses(p.GetEgressRestricted())
	if err != nil {
		return err
	}
	ingressR4, ingressR6, err := addresses(p.GetIngressRestricted())
	if err != nil {
		return err
	}
	b.rule(forward, zone(reg32(0)), exprs{cmpNeq(reg32(0), zoneKey(defaultZone)), verdict(expr.VerdictAccept)})
	b.rule(forward, exprs{
		&expr.Ct{Key: expr.CtKeySTATE, Register: unix.NFT_REG_1},
		&expr.Bitwise{SourceRegister: unix.NFT_REG_1, DestRegister: unix.NFT_REG_1, Len: 4,
			Mask: native32(expr.CtStateBitESTABLISHED | expr.CtStateBitRELATED), Xor: native32(0)},
		cmpNeq(unix.NFT_REG_1, native32(0)), verdict(expr.VerdictAccept)})
	// Decapsulated from another node (re-entered through atl-tx): checked there.
	b.rule(forward, exprs{&expr.Meta{Key: metaSDIFName, Register: unix.NFT_REG_1},
		cmpEq(unix.NFT_REG_1, []byte("atl-tx")), verdict(expr.VerdictAccept)})
	for _, d := range []struct {
		name       string
		side       field
		restricted [2][][]byte
		allow      [2]allow
	}{
		{"egress", fSrc, [2][][]byte{egressR4, egressR6}, [2]allow{egress4, egress6}},
		{"ingress", fDst, [2][][]byte{ingressR4, ingressR6}, [2]allow{ingress4, ingress6}},
	} {
		for i, v6 := range []bool{false, true} {
			name := d.name + family(v6)
			check := b.c.AddChain(&nftables.Chain{Name: name, Table: b.t})
			for kind, elems := range [][]element{d.allow[i].any, d.allow[i].proto, d.allow[i].port} {
				fields := []field{fSrc, fDst, fProto, fPort}[:2+kind]
				var ranges []nftables.SetElement
				for _, e := range elems {
					ranges = append(ranges, nftables.SetElement{Key: e.key, KeyEnd: e.end})
				}
				s := b.set(&nftables.Set{Name: fmt.Sprintf("%s_allow%d", name, kind), Interval: true, Concatenation: true,
					KeyType: keyType(v6, fields...)}, ranges)
				b.rule(check, load(v6, fields...), exprs{lookup(s), verdict(expr.VerdictReturn)})
			}
			b.rule(check, exprs{verdict(expr.VerdictDrop)})
			var keys []nftables.SetElement
			for _, a := range d.restricted[i] {
				keys = append(keys, nftables.SetElement{Key: a})
			}
			r := b.set(&nftables.Set{Name: name + "_restricted", KeyType: keyType(v6, d.side)}, keys)
			b.rule(forward, nfproto(v6), load(v6, d.side), exprs{lookup(r), &expr.Verdict{Kind: expr.VerdictJump, Chain: name}})
		}
	}
	return nil
}

func (b *builder) set(s *nftables.Set, elems []nftables.SetElement) *nftables.Set {
	s.Table = b.t
	if err := b.c.AddSet(s, elems); err != nil && b.err == nil {
		b.err = fmt.Errorf("set %s: %w", s.Name, err)
	}
	return s
}

func (b *builder) chain(name string, typ nftables.ChainType, hook *nftables.ChainHook, prio *nftables.ChainPriority) *nftables.Chain {
	return b.c.AddChain(&nftables.Chain{Name: name, Table: b.t, Type: typ, Hooknum: hook, Priority: prio})
}

func (b *builder) rule(c *nftables.Chain, parts ...exprs) {
	b.c.AddRule(&nftables.Rule{Table: b.t, Chain: c, Exprs: slices.Concat(parts...)})
}

type exprs = []expr.Any

type field int

const (
	fZone field = iota // meta mark & 0xffff
	fSrc
	fDst
	fProto // meta l4proto
	fPort  // th dport
)

// load puts fields into consecutive registers from reg32(0): the layout of a
// concatenated set key.
func load(v6 bool, fields ...field) exprs {
	var out exprs
	r := uint32(0)
	for _, f := range fields {
		switch f {
		case fZone:
			out = append(out, zone(reg32(r))...)
			r++
		case fSrc, fDst:
			off, n := uint32(12), uint32(4)
			if v6 {
				off, n = 8, 16
			}
			if f == fDst {
				off += n
			}
			out = append(out, &expr.Payload{DestRegister: reg32(r), Base: expr.PayloadBaseNetworkHeader, Offset: off, Len: n})
			r += words(v6)
		case fProto:
			out = append(out, l4proto(reg32(r)))
			r++
		case fPort:
			out = append(out, dport(reg32(r)))
			r++
		}
	}
	return out
}

// keyType is the set key type matching load(v6, fields...).
func keyType(v6 bool, fields ...field) nftables.SetDatatype {
	types := make([]nftables.SetDatatype, len(fields))
	for i, f := range fields {
		switch f {
		case fZone:
			types[i] = nftables.TypeMark
		case fSrc, fDst:
			types[i] = nftables.TypeIPAddr
			if v6 {
				types[i] = nftables.TypeIP6Addr
			}
		case fProto:
			types[i] = nftables.TypeInetProto
		case fPort:
			types[i] = nftables.TypeInetService
		}
	}
	if len(types) == 1 {
		return types[0]
	}
	return nftables.MustConcatSetType(types...)
}

func reg32(i uint32) uint32 { return unix.NFT_REG32_00 + i }

func words(v6 bool) uint32 {
	if v6 {
		return 4
	}
	return 1
}

func zone(reg uint32) exprs {
	return exprs{
		&expr.Meta{Key: expr.MetaKeyMARK, Register: reg},
		&expr.Bitwise{SourceRegister: reg, DestRegister: reg, Len: 4, Mask: zoneKey(0xffff), Xor: zoneKey(0)},
	}
}

// ctZone sets the conntrack zone, both directions, from reg32(0).
func ctZone() *expr.Ct {
	return &expr.Ct{Key: expr.CtKeyZONE, Register: reg32(0), SourceRegister: true}
}

func nfproto(v6 bool) exprs {
	p := byte(unix.NFPROTO_IPV4)
	if v6 {
		p = unix.NFPROTO_IPV6
	}
	return exprs{&expr.Meta{Key: expr.MetaKeyNFPROTO, Register: unix.NFT_REG_1}, cmpEq(unix.NFT_REG_1, []byte{p})}
}

func l4proto(reg uint32) *expr.Meta { return &expr.Meta{Key: expr.MetaKeyL4PROTO, Register: reg} }

func dport(reg uint32) *expr.Payload {
	return &expr.Payload{DestRegister: reg, Base: expr.PayloadBaseTransportHeader, Offset: 2, Len: 2}
}

func lookup(s *nftables.Set) *expr.Lookup {
	return &expr.Lookup{SourceRegister: reg32(0), SetName: s.Name, SetID: s.ID}
}

func cmpEq(reg uint32, data []byte) *expr.Cmp {
	return &expr.Cmp{Op: expr.CmpOpEq, Register: reg, Data: data}
}

func cmpNeq(reg uint32, data []byte) *expr.Cmp {
	return &expr.Cmp{Op: expr.CmpOpNeq, Register: reg, Data: data}
}

func verdict(k expr.VerdictKind) *expr.Verdict { return &expr.Verdict{Kind: k} }

func natFamily(v6 bool) uint32 {
	if v6 {
		return unix.NFPROTO_IPV6
	}
	return unix.NFPROTO_IPV4
}

func family(v6 bool) string {
	if v6 {
		return "6"
	}
	return "4"
}

func uniq(elems []nftables.SetElement) []nftables.SetElement {
	seen := map[string]bool{}
	return slices.DeleteFunc(elems, func(e nftables.SetElement) bool {
		k := string(e.Key)
		dup := seen[k]
		seen[k] = true
		return dup
	})
}
