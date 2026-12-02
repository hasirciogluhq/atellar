package dns

import "net/netip"

// asker returns the namespace of the container behind host veth ifindex
// if src is its address, else 0 (the reserved namespace ID): host
// processes and containers the agent has not registered yet.
func (s *server) asker(ifindex int, src netip.Addr) uint32 {
	ep, ok, err := s.endpoints.Lookup(ifindex)
	if err != nil {
		s.log.Warn("endpoint lookup", "ifindex", ifindex, "err", err)
	}
	if !ok || (ep.IPv4 != src && ep.IPv6 != src) {
		return 0
	}
	return ep.NamespaceID
}
