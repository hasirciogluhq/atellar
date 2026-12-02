// Package ipam is the address logic: the Hub cuts blocks out of pools and
// hands them to clusters per namespace; the Manager allocates container
// addresses from its blocks. A freed address is not reused for Cooldown.
package ipam

import (
	"errors"
	"fmt"
	"math/big"
	"net/netip"
	"time"
)

// Cooldown keeps a freed address unused so stale routes, DNS answers and
// conntrack entries cannot reach its next owner.
const Cooldown = 10 * time.Minute

// Block sizes handed to a cluster per namespace.
const (
	BlockBits4 = 26
	BlockBits6 = 120
)

var (
	// ErrExhausted: no free address (Allocator) or block (NextBlock).
	ErrExhausted = errors.New("address space exhausted")
)

// NextBlock returns the first prefix of length bits inside pool that overlaps
// none of used.
func NextBlock(pool netip.Prefix, bits int, used []netip.Prefix) (netip.Prefix, error) {
	if bits < pool.Bits() || bits > pool.Addr().BitLen() {
		return netip.Prefix{}, fmt.Errorf("block /%d does not fit pool %s", bits, pool)
	}
	count := new(big.Int).Lsh(big.NewInt(1), uint(bits-pool.Bits()))
	for i := big.NewInt(0); i.Cmp(count) < 0; i.Add(i, big.NewInt(1)) {
		start := offset(pool.Masked().Addr(), new(big.Int).Lsh(i, uint(pool.Addr().BitLen()-bits)))
		cand := netip.PrefixFrom(start, bits)
		free := true
		for _, u := range used {
			if u.Overlaps(cand) {
				free = false
				break
			}
		}
		if free {
			return cand, nil
		}
	}
	return netip.Prefix{}, ErrExhausted
}

// Nth returns the n-th address of prefix (0 = the prefix address).
func Nth(prefix netip.Prefix, n int64) (netip.Addr, error) {
	size := new(big.Int).Lsh(big.NewInt(1), uint(prefix.Addr().BitLen()-prefix.Bits()))
	if n < 0 || big.NewInt(n).Cmp(size) >= 0 {
		return netip.Addr{}, ErrExhausted
	}
	return offset(prefix.Masked().Addr(), big.NewInt(n)), nil
}

func offset(a netip.Addr, n *big.Int) netip.Addr {
	b := a.AsSlice()
	v := new(big.Int).SetBytes(b)
	v.Add(v, n)
	out := v.FillBytes(make([]byte, len(b)))
	addr, _ := netip.AddrFromSlice(out)
	return addr
}

// Allocator hands out addresses of one family from a set of blocks.
type Allocator struct {
	blocks   []netip.Prefix
	used     map[netip.Addr]string
	cooldown map[netip.Addr]time.Time
}

func NewAllocator() *Allocator {
	return &Allocator{used: map[netip.Addr]string{}, cooldown: map[netip.Addr]time.Time{}}
}

// AddBlock adds a block; adding a known block is a no-op.
func (a *Allocator) AddBlock(p netip.Prefix) {
	for _, b := range a.blocks {
		if b == p {
			return
		}
	}
	a.blocks = append(a.blocks, p.Masked())
}

// Use records an address that is already taken (rebuilt from reports).
func (a *Allocator) Use(addr netip.Addr, owner string) {
	a.used[addr] = owner
	delete(a.cooldown, addr)
}

// Owner returns who holds an address.
func (a *Allocator) Owner(addr netip.Addr) (string, bool) {
	o, ok := a.used[addr]
	return o, ok
}

// Allocate returns a free address outside cooldown; ErrExhausted means the
// caller needs another block.
func (a *Allocator) Allocate(owner string, now time.Time) (netip.Addr, error) {
	for _, b := range a.blocks {
		for addr := b.Addr(); b.Contains(addr); addr = addr.Next() {
			if _, taken := a.used[addr]; taken {
				continue
			}
			if until, cooling := a.cooldown[addr]; cooling {
				if now.Before(until) {
					continue
				}
				delete(a.cooldown, addr)
			}
			a.used[addr] = owner
			return addr, nil
		}
	}
	return netip.Addr{}, ErrExhausted
}

// Release frees an address after the cooldown.
func (a *Allocator) Release(addr netip.Addr, now time.Time) {
	if _, ok := a.used[addr]; !ok {
		return
	}
	delete(a.used, addr)
	a.cooldown[addr] = now.Add(Cooldown)
}

// Cool marks an address as cooling until the given time (restored state).
func (a *Allocator) Cool(addr netip.Addr, until time.Time) {
	if _, taken := a.used[addr]; !taken {
		a.cooldown[addr] = until
	}
}

// Free counts addresses that can be allocated now.
func (a *Allocator) Free(now time.Time) int {
	n := 0
	for _, b := range a.blocks {
		for addr := b.Addr(); b.Contains(addr); addr = addr.Next() {
			if _, taken := a.used[addr]; taken {
				continue
			}
			if until, ok := a.cooldown[addr]; ok && now.Before(until) {
				continue
			}
			n++
		}
	}
	return n
}
