//! The address logic: the Hub cuts blocks out of pools and hands them to
//! clusters per namespace; the Manager allocates container addresses from its
//! blocks. A freed address is not reused for [`COOLDOWN`].

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, SystemTime};

use ipnet::IpNet;

/// Keeps a freed address unused so stale routes, DNS answers and conntrack
/// entries cannot reach its next owner.
pub const COOLDOWN: Duration = Duration::from_secs(10 * 60);

/// Sizes of the blocks handed to a cluster per namespace.
pub const BLOCK_BITS_4: u8 = 26;
pub const BLOCK_BITS_6: u8 = 120;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// No free address or block.
    #[error("address space exhausted")]
    Exhausted,
    #[error("block /{bits} does not fit pool {pool}")]
    BlockSize { bits: u8, pool: IpNet },
}

/// The first prefix of length `bits` inside `pool` that overlaps none of `used`.
pub fn next_block(pool: IpNet, bits: u8, used: &[IpNet]) -> Result<IpNet, Error> {
    let block = match IpNet::new(pool.network(), bits) {
        Ok(block) if bits >= pool.prefix_len() => block,
        _ => return Err(Error::BlockSize { bits, pool }),
    };
    let last_host = number(block.hostmask());
    let mut used: Vec<_> = used
        .iter()
        .filter(|u| u.addr().is_ipv4() == pool.addr().is_ipv4())
        .map(|u| (number(u.network()), number(u.broadcast())))
        .collect();
    used.sort_unstable();
    let mut start = number(block.network());
    for (first, last) in used {
        if first > start | last_host {
            break;
        }
        if last >= start {
            // The first block after the used prefix.
            start = (last | last_host).checked_add(1).ok_or(Error::Exhausted)?;
        }
    }
    if start > number(pool.broadcast()) {
        return Err(Error::Exhausted);
    }
    Ok(IpNet::new_assert(address(start, pool.addr().is_ipv4()), bits))
}

/// The `n`-th address of `prefix` (0 is the prefix address).
pub fn nth(prefix: IpNet, n: u64) -> Result<IpAddr, Error> {
    let nth = number(prefix.network()).checked_add(n.into()).filter(|nth| *nth <= number(prefix.broadcast()));
    nth.map(|nth| address(nth, prefix.addr().is_ipv4())).ok_or(Error::Exhausted)
}

fn number(addr: IpAddr) -> u128 {
    match addr {
        IpAddr::V4(a) => a.to_bits().into(),
        IpAddr::V6(a) => a.to_bits(),
    }
}

fn address(number: u128, v4: bool) -> IpAddr {
    if v4 { Ipv4Addr::from_bits(number as u32).into() } else { Ipv6Addr::from_bits(number).into() }
}

/// Hands out addresses of one family from a set of blocks.
#[derive(Debug, Default)]
pub struct Allocator {
    blocks: Vec<IpNet>,
    used: HashMap<IpAddr, String>,
    /// When each freed address may be used again.
    cooldown: HashMap<IpAddr, SystemTime>,
}

impl Allocator {
    /// Adds a block; adding a known block changes nothing.
    pub fn add_block(&mut self, block: IpNet) {
        let block = block.trunc();
        if !self.blocks.contains(&block) {
            self.blocks.push(block);
        }
    }

    /// Records an address that is already taken (rebuilt from reports).
    pub fn take(&mut self, addr: IpAddr, owner: impl Into<String>) {
        self.used.insert(addr, owner.into());
        self.cooldown.remove(&addr);
    }

    /// Who holds an address.
    pub fn owner(&self, addr: IpAddr) -> Option<&str> {
        self.used.get(&addr).map(String::as_str)
    }

    /// Takes a free address outside its cooldown; [`Error::Exhausted`] means
    /// the caller needs another block.
    pub fn allocate(&mut self, owner: impl Into<String>, now: SystemTime) -> Result<IpAddr, Error> {
        let addr = self
            .blocks
            .iter()
            .flat_map(|b| {
                let v4 = b.addr().is_ipv4();
                (number(b.network())..=number(b.broadcast())).map(move |n| address(n, v4))
            })
            .find(|a| !self.used.contains_key(a) && self.cooldown.get(a).is_none_or(|until| *until <= now))
            .ok_or(Error::Exhausted)?;
        self.take(addr, owner);
        Ok(addr)
    }

    /// Frees an address after the cooldown.
    pub fn release(&mut self, addr: IpAddr, now: SystemTime) {
        if self.used.remove(&addr).is_some() {
            self.cooldown.insert(addr, now + COOLDOWN);
        }
    }

    /// Marks a free address as cooling until the given time (restored state).
    pub fn cool(&mut self, addr: IpAddr, until: SystemTime) {
        if !self.used.contains_key(&addr) {
            self.cooldown.insert(addr, until);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;

    fn p(s: &str) -> IpNet {
        s.parse().unwrap()
    }

    #[test]
    fn next_blocks() {
        for (name, pool, bits, used, want) in [
            ("first", "10.128.0.0/9", 26, &[][..], Some("10.128.0.0/26")),
            ("skips used", "10.128.0.0/9", 26, &["10.128.0.64/26", "10.128.0.0/26"], Some("10.128.0.128/26")),
            ("fills a gap", "10.128.0.0/9", 26, &["10.128.0.0/26", "10.128.0.128/26"], Some("10.128.0.64/26")),
            ("skips overlapping bigger", "10.128.0.0/9", 26, &["10.128.0.0/24"], Some("10.128.1.0/26")),
            (
                "skips overlapping smaller",
                "10.128.0.0/9",
                26,
                &["10.128.0.70/32", "10.128.0.0/30"],
                Some("10.128.0.128/26"),
            ),
            ("nested", "10.128.0.0/9", 26, &["10.128.0.0/24", "10.128.0.0/26"], Some("10.128.1.0/26")),
            ("used outside the pool", "10.128.0.0/9", 26, &["10.0.0.0/16", "10.0.0.0/8"], None),
            ("other family", "10.128.0.0/9", 26, &["::/0"], Some("10.128.0.0/26")),
            ("pool with host bits", "10.128.0.9/9", 26, &["10.0.0.0/16"], Some("10.128.0.0/26")),
            ("v6", "fd00:a7e1:1::/48", 120, &["fd00:a7e1:1::/120"], Some("fd00:a7e1:1::100/120")),
            ("whole pool", "10.0.0.0/26", 26, &[], Some("10.0.0.0/26")),
            ("exhausted", "10.0.0.0/25", 26, &["10.0.0.0/26", "10.0.0.64/26"], None),
            ("exhausted at the end of the space", "ffff::/16", 16, &["ffff::/16"], None),
        ] {
            let used: Vec<_> = used.iter().map(|u| p(u)).collect();
            assert_eq!(next_block(p(pool), bits, &used), want.map(p).ok_or(Error::Exhausted), "{name}");
        }
        for bits in [24, 33] {
            let pool = p("10.0.0.0/25");
            assert_eq!(next_block(pool, bits, &[]), Err(Error::BlockSize { bits, pool }));
        }
    }

    #[test]
    fn nth_address() {
        for (prefix, n, want) in [
            ("100.64.0.0/10", 1, Some("100.64.0.1")),
            ("100.64.0.0/10", 256, Some("100.64.1.0")),
            ("fd00::/64", 17, Some("fd00::11")),
            ("10.0.0.0/30", 3, Some("10.0.0.3")),
            ("10.0.0.0/30", 4, None),
            ("255.255.255.252/30", 4, None),
        ] {
            assert_eq!(nth(p(prefix), n).ok(), want.map(|w| w.parse().unwrap()), "{prefix} {n}");
        }
    }

    #[test]
    fn cooldown() {
        let mut a = Allocator::default();
        a.add_block(p("10.0.0.0/31"));
        a.add_block(p("10.0.0.1/31"));
        let now = UNIX_EPOCH;

        let x = a.allocate("a", now).unwrap();
        let y = a.allocate("b", now).unwrap();
        assert_eq!(a.allocate("c", now), Err(Error::Exhausted));
        a.release(x, now);
        assert_eq!(a.owner(x), None);
        assert_eq!(a.allocate("c", now + COOLDOWN - Duration::from_secs(1)), Err(Error::Exhausted));
        assert_eq!(a.allocate("c", now + COOLDOWN), Ok(x));
        assert_eq!(a.owner(y), Some("b"));
        a.release(y, now);
        a.take(y, "d");
        assert_eq!(a.owner(y), Some("d"));
        assert_eq!(a.allocate("e", now + 2 * COOLDOWN), Err(Error::Exhausted));
    }

    #[test]
    fn restored_cooldown() {
        let mut a = Allocator::default();
        a.add_block(p("10.0.0.0/31"));
        let (x, y) = ("10.0.0.0".parse().unwrap(), "10.0.0.1".parse().unwrap());
        a.take(y, "b");
        a.cool(x, UNIX_EPOCH + COOLDOWN);
        a.cool(y, UNIX_EPOCH + COOLDOWN);
        assert_eq!(a.owner(y), Some("b"));
        assert_eq!(a.allocate("a", UNIX_EPOCH), Err(Error::Exhausted));
        // Releasing an address nobody holds starts no cooldown.
        a.release(x, UNIX_EPOCH + COOLDOWN);
        assert_eq!(a.allocate("a", UNIX_EPOCH + COOLDOWN), Ok(x));
    }
}
