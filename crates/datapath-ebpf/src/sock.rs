//! Socket load balancing: cgroup hooks rewrite a ServiceIP to a backend when a
//! socket connects or sends, and back when it reads the peer address.

use core::{
    num::NonZeroU32,
    ptr::{read_volatile, write_volatile},
};

use atellar_datapath_abi::{Addr, RevKey, SvcKey, SvcValue};
use aya_ebpf::{
    bindings::{BPF_ANY, bpf_sock_addr},
    helpers::{bpf_get_current_cgroup_id, bpf_get_prandom_u32, bpf_get_socket_cookie},
    macros::cgroup_sock_addr,
    programs::SockAddrContext,
};

use crate::maps::{CGROUP_DOMAIN, DOMAINS, SERVICES, SOCK_REV};

/// Every program lets the call through; at most it changes the address.
const PROCEED: i32 = 1;

#[cgroup_sock_addr(connect4)]
pub fn connect4(ctx: SockAddrContext) -> i32 {
    balance::<false>(Socket(ctx.sock_addr))
}

#[cgroup_sock_addr(connect6)]
pub fn connect6(ctx: SockAddrContext) -> i32 {
    balance::<true>(Socket(ctx.sock_addr))
}

#[cgroup_sock_addr(sendmsg4)]
pub fn sendmsg4(ctx: SockAddrContext) -> i32 {
    balance::<false>(Socket(ctx.sock_addr))
}

#[cgroup_sock_addr(sendmsg6)]
pub fn sendmsg6(ctx: SockAddrContext) -> i32 {
    balance::<true>(Socket(ctx.sock_addr))
}

#[cgroup_sock_addr(recvmsg4)]
pub fn recvmsg4(ctx: SockAddrContext) -> i32 {
    reverse::<false>(Socket(ctx.sock_addr))
}

#[cgroup_sock_addr(recvmsg6)]
pub fn recvmsg6(ctx: SockAddrContext) -> i32 {
    reverse::<true>(Socket(ctx.sock_addr))
}

#[cgroup_sock_addr(getpeername4)]
pub fn getpeername4(ctx: SockAddrContext) -> i32 {
    reverse::<false>(Socket(ctx.sock_addr))
}

#[cgroup_sock_addr(getpeername6)]
pub fn getpeername6(ctx: SockAddrContext) -> i32 {
    reverse::<true>(Socket(ctx.sock_addr))
}

/// The hook's context. The verifier only accepts whole-field accesses to it;
/// volatile keeps the compiler from narrowing or merging them.
#[derive(Clone, Copy)]
struct Socket(*mut bpf_sock_addr);

impl Socket {
    /// The caller's routing domain: that of its container cgroup, or of the VRF
    /// the socket is bound to (host processes).
    #[inline(always)]
    fn domain(self) -> Option<u32> {
        unsafe {
            if let Some(domain) = CGROUP_DOMAIN.get(&bpf_get_current_cgroup_id()) {
                return Some(*domain);
            }
            let sk = read_volatile(&raw const (*self.0).__bindgen_anon_1.sk);
            DOMAINS.get(&read_volatile(&raw const (*sk).bound_dev_if)).copied()
        }
    }

    #[inline(always)]
    fn cookie(self) -> u64 {
        unsafe { bpf_get_socket_cookie(self.0.cast()) }
    }

    #[inline(always)]
    fn proto(self) -> u8 {
        unsafe { read_volatile(&raw const (*self.0).protocol) as u8 }
    }

    #[inline(always)]
    fn addr<const V6: bool>(self) -> Addr {
        unsafe {
            if V6 {
                let ip = &raw const (*self.0).user_ip6;
                Addr([
                    read_volatile(&raw const (*ip)[0]),
                    read_volatile(&raw const (*ip)[1]),
                    read_volatile(&raw const (*ip)[2]),
                    read_volatile(&raw const (*ip)[3]),
                ])
            } else {
                Addr::v4(read_volatile(&raw const (*self.0).user_ip4))
            }
        }
    }

    #[inline(always)]
    fn port(self) -> u16 {
        unsafe { read_volatile(&raw const (*self.0).user_port) as u16 }
    }

    #[inline(always)]
    fn set<const V6: bool>(self, to: &SvcValue) {
        let addr = &to.addr.0;
        unsafe {
            if V6 {
                let ip = &raw mut (*self.0).user_ip6;
                write_volatile(&raw mut (*ip)[0], addr[0]);
                write_volatile(&raw mut (*ip)[1], addr[1]);
                write_volatile(&raw mut (*ip)[2], addr[2]);
                write_volatile(&raw mut (*ip)[3], addr[3]);
            } else {
                write_volatile(&raw mut (*self.0).user_ip4, addr[3]);
            }
            write_volatile(&raw mut (*self.0).user_port, to.port.into());
        }
    }
}

/// Picks a random backend, a local one if there is any, and remembers the
/// service for the socket's reverse translation.
#[inline(always)]
fn balance<const V6: bool>(socket: Socket) -> i32 {
    let Some(domain_id) = socket.domain() else { return PROCEED };
    let mut key =
        SvcKey { domain_id, addr: socket.addr::<V6>(), port: socket.port(), proto: socket.proto(), _pad: 0, slot: 0 };
    let Some(service) = (unsafe { SERVICES.get(&key) }) else { return PROCEED };
    let candidates = if service.local != 0 { service.local } else { service.count };
    let Some(candidates) = NonZeroU32::new(candidates.into()) else { return PROCEED };
    key.slot = 1 + unsafe { bpf_get_prandom_u32() } % candidates;
    let Some(backend) = (unsafe { SERVICES.get(&key) }) else { return PROCEED };

    let rev = RevKey { cookie: socket.cookie(), addr: backend.addr, port: backend.port, _pad: [0; 6] };
    let original = SvcValue { addr: key.addr, port: key.port, ..Default::default() };
    // Without the entry the connection works, but shows the backend as its peer.
    let _ = SOCK_REV.insert(&rev, &original, BPF_ANY.into());
    socket.set::<V6>(backend);
    PROCEED
}

#[inline(always)]
fn reverse<const V6: bool>(socket: Socket) -> i32 {
    let rev = RevKey { cookie: socket.cookie(), addr: socket.addr::<V6>(), port: socket.port(), _pad: [0; 6] };
    if let Some(service) = unsafe { SOCK_REV.get(&rev) } {
        socket.set::<V6>(service);
    }
    PROCEED
}
