//! Tracked connections, over ctnetlink: not every kernel has them in /proc.

use std::net::IpAddr;

use anyhow::{Context, Result, bail};
use netlink_sys::{Socket, protocols::NETLINK_NETFILTER};
use nix::{
    errno::Errno,
    libc::{self, c_int},
};

use crate::netlink::Attrs;

const HEADER_LEN: usize = 20;
const IPCTNL_MSG_CT_GET: c_int = 1;
const IPCTNL_MSG_CT_DELETE: c_int = 2;
// Attribute types of linux/netfilter/nfnetlink_conntrack.h.
#[cfg(test)]
pub const CTA_TUPLE_ORIG: u16 = 1;
const CTA_TUPLE_REPLY: u16 = 2;
const CTA_MARK: u16 = 8;
const CTA_ID: u16 = 12;
const CTA_MARK_MASK: u16 = 21;
pub const CTA_TUPLE_IP: u16 = 1;
const CTA_IP_V4_SRC: u16 = 1;
const CTA_IP_V6_SRC: u16 = 3;

/// A tracked connection: its family and attributes.
pub struct Entry {
    family: u8,
    attrs: Vec<u8>,
}

impl Entry {
    /// The attribute at `path`, from the outer one to the inner one.
    pub fn attr(&self, path: &[u16]) -> Option<&[u8]> {
        path.iter().try_fold(&self.attrs[..], |mut attrs, &kind| {
            while attrs.len() >= 4 {
                let len = u16::from_ne_bytes([attrs[0], attrs[1]]) as usize;
                if u16::from_ne_bytes([attrs[2], attrs[3]]) & !(libc::NLA_F_NESTED as u16) == kind {
                    return attrs.get(4..len);
                }
                attrs = attrs.get(len.max(4).next_multiple_of(4)..).unwrap_or_default();
            }
            None
        })
    }

    fn mark_and_server(&self) -> Option<(u32, IpAddr)> {
        let source = |kind| self.attr(&[CTA_TUPLE_REPLY, CTA_TUPLE_IP, kind]);
        let server = match (source(CTA_IP_V4_SRC), source(CTA_IP_V6_SRC)) {
            (Some(v4), _) => <[u8; 4]>::try_from(v4).ok()?.into(),
            (_, v6) => <[u8; 16]>::try_from(v6?).ok()?.into(),
        };
        Some((u32::from_be_bytes(self.attr(&[CTA_MARK])?.try_into().ok()?), server))
    }
}

/// Connections with all of `bits` in their mark.
pub fn list(bits: u32) -> Result<Vec<Entry>> {
    let mut filter = Attrs::default();
    filter.int(CTA_MARK, bits as c_int).int(CTA_MARK_MASK, bits as c_int);
    let socket = Socket::new(NETLINK_NETFILTER)?;
    request(&socket, IPCTNL_MSG_CT_GET, libc::NLM_F_DUMP, libc::AF_UNSPEC as u8, &filter)?;
    let mut entries = Vec::new();
    loop {
        let (reply, _) = socket.recv_from_full()?;
        let mut rest = &reply[..];
        while rest.len() >= HEADER_LEN {
            let len = u32::from_ne_bytes(rest[..4].try_into()?) as usize;
            let message = rest.get(..len).context("a cut message")?;
            match c_int::from(u16::from_ne_bytes([message[4], message[5]])) {
                libc::NLMSG_DONE => return Ok(entries),
                libc::NLMSG_ERROR => bail!("list connections: {}", Errno::from_raw(-code(message))),
                _ => entries.push(Entry { family: message[16], attrs: message[HEADER_LEN..].into() }),
            }
            rest = rest.get(len.next_multiple_of(4)..).unwrap_or_default();
        }
    }
}

/// Deletes the connections with all of `bits` in their mark for which `ended`
/// holds, given the mark and the address of the server.
pub fn delete(bits: u32, ended: impl Fn(u32, IpAddr) -> bool) -> Result<()> {
    let socket = Socket::new(NETLINK_NETFILTER)?;
    for entry in list(bits)? {
        let Some((mark, server)) = entry.mark_and_server() else { continue };
        let (Some(tuple), Some(id)) = (entry.attr(&[CTA_TUPLE_REPLY]), entry.attr(&[CTA_ID])) else { continue };
        if !ended(mark, server) {
            continue;
        }
        let mut key = Attrs::default();
        key.bytes(CTA_TUPLE_REPLY | libc::NLA_F_NESTED as u16, tuple).bytes(CTA_ID, id);
        request(&socket, IPCTNL_MSG_CT_DELETE, libc::NLM_F_ACK, entry.family, &key)?;
        let (reply, _) = socket.recv_from_full()?;
        // One that ended meanwhile is fine.
        let code = code(&reply);
        if code != 0 && code != -libc::ENOENT {
            bail!("delete a connection: {}", Errno::from_raw(-code));
        }
    }
    Ok(())
}

fn request(socket: &Socket, kind: c_int, flags: c_int, family: u8, attrs: &Attrs) -> Result<()> {
    let attrs = attrs.as_bytes();
    let message = [
        // struct nlmsghdr
        &((HEADER_LEN + attrs.len()) as u32).to_ne_bytes()[..],
        &((libc::NFNL_SUBSYS_CTNETLINK << 8 | kind) as u16).to_ne_bytes(),
        &((libc::NLM_F_REQUEST | flags) as u16).to_ne_bytes(),
        &[0; 8],
        // struct nfgenmsg
        &[family, libc::NFNETLINK_V0 as u8, 0, 0],
        attrs,
    ];
    socket.send(&message.concat(), 0)?;
    Ok(())
}

/// The negative errno of an NLMSG_ERROR message.
fn code(message: &[u8]) -> c_int {
    message.get(16..20).and_then(|b| b.try_into().ok()).map_or(0, c_int::from_ne_bytes)
}
