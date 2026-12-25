//! nfnetlink transactions: attributes, messages and the batch that commits
//! them.

use std::io::ErrorKind;

use anyhow::{Context, Result, anyhow};
use netlink_sys::{Socket, protocols::NETLINK_NETFILTER};
use nix::{
    errno::Errno,
    libc::{self, c_int},
    sys::socket::{setsockopt, sockopt::SndBufForce},
};

const HEADER_LEN: usize = 16;

/// Netlink attributes under construction. Integers are big-endian, the byte
/// order of nftables attributes.
#[derive(Default)]
pub struct Attrs(Vec<u8>);

impl Attrs {
    pub fn bytes(&mut self, kind: u16, value: &[u8]) -> &mut Self {
        self.attr(kind, |a| a.0.extend_from_slice(value))
    }

    pub fn int(&mut self, kind: u16, value: c_int) -> &mut Self {
        self.bytes(kind, &value.to_be_bytes())
    }

    /// A NUL-terminated string.
    pub fn str(&mut self, kind: u16, value: &str) -> &mut Self {
        self.attr(kind, |a| {
            a.0.extend_from_slice(value.as_bytes());
            a.0.push(0);
        })
    }

    pub fn nest(&mut self, kind: u16, content: impl FnOnce(&mut Self)) -> &mut Self {
        self.attr(kind | libc::NLA_F_NESTED as u16, content)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn append(&mut self, attrs: &Self) -> &mut Self {
        self.0.extend_from_slice(&attrs.0);
        self
    }

    fn attr(&mut self, kind: u16, content: impl FnOnce(&mut Self)) -> &mut Self {
        let start = self.0.len();
        self.0.extend_from_slice(&[0; 2]);
        self.0.extend_from_slice(&kind.to_ne_bytes());
        content(self);
        let len = u16::try_from(self.0.len() - start).expect("netlink attribute over 64 KiB");
        self.0[start..start + 2].copy_from_slice(&len.to_ne_bytes());
        self.0.resize(self.0.len().next_multiple_of(4), 0);
        self
    }
}

/// Messages the kernel applies all together or not at all.
pub struct Batch {
    messages: Attrs,
    /// What each message does, by sequence number, for error messages.
    subjects: Vec<String>,
}

impl Batch {
    pub fn new() -> Self {
        let mut batch = Self { messages: Attrs::default(), subjects: Vec::new() };
        batch.control(libc::NFNL_MSG_BATCH_BEGIN);
        batch
    }

    fn control(&mut self, kind: c_int) {
        let subsystem = libc::NFNL_SUBSYS_NFTABLES as u16;
        self.message(kind as u16, 0, libc::AF_UNSPEC, subsystem, "transaction".into(), |_| {});
    }

    /// Adds an NFT_MSG_* message about an object of the inet family.
    pub fn push(&mut self, kind: c_int, flags: c_int, subject: String, content: impl FnOnce(&mut Attrs)) {
        let kind = (libc::NFNL_SUBSYS_NFTABLES << 8 | kind) as u16;
        self.message(kind, flags as u16, libc::NFPROTO_INET, 0, subject, content);
    }

    fn message(
        &mut self,
        kind: u16,
        flags: u16,
        family: c_int,
        resource: u16,
        subject: String,
        content: impl FnOnce(&mut Attrs),
    ) {
        let start = self.messages.0.len();
        let seq = self.subjects.len() as u32;
        let buf = &mut self.messages.0;
        // struct nlmsghdr
        buf.extend_from_slice(&[0; 4]);
        buf.extend_from_slice(&kind.to_ne_bytes());
        buf.extend_from_slice(&(libc::NLM_F_REQUEST as u16 | flags).to_ne_bytes());
        buf.extend_from_slice(&seq.to_ne_bytes());
        buf.extend_from_slice(&[0; 4]);
        // struct nfgenmsg
        buf.extend_from_slice(&[family as u8, libc::NFNETLINK_V0 as u8]);
        buf.extend_from_slice(&resource.to_be_bytes());
        content(&mut self.messages);
        let len = (self.messages.0.len() - start) as u32;
        self.messages.0[start..start + 4].copy_from_slice(&len.to_ne_bytes());
        self.subjects.push(subject);
    }

    /// Sends the batch and waits for the outcome.
    pub fn commit(mut self) -> Result<()> {
        self.control(libc::NFNL_MSG_BATCH_END);
        self.send().context("nftables")
    }

    fn send(&self) -> Result<()> {
        let socket = Socket::new(NETLINK_NETFILTER)?;
        socket.set_non_blocking(true)?;
        // Errors without a copy of the rejected message.
        socket.set_cap_ack(true)?;
        // The kernel takes a batch only as one datagram, however large.
        let batch = &self.messages.0;
        setsockopt(&socket, SndBufForce, &(batch.len() + 4096))?;
        let sent = socket.send(batch, 0)?;
        if sent != batch.len() {
            return Err(anyhow!("sent {sent} of {} bytes", batch.len()));
        }
        // The transaction ran inside send: every error is queued by now, the
        // first one in front, and none means that it was committed.
        let mut lost = Ok(());
        loop {
            match socket.recv_from_full() {
                Ok((reply, _)) => {
                    if let Some(e) = self.rejection(&reply) {
                        return Err(e);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return lost,
                // More errors than fit the queue; the first ones are in it.
                Err(e) if e.raw_os_error() == Some(libc::ENOBUFS) => lost = Err(e.into()),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// The error in a reply: a struct nlmsghdr with the sequence number of the
    /// rejected message, then the negative errno.
    fn rejection(&self, reply: &[u8]) -> Option<anyhow::Error> {
        let kind = u16::from_ne_bytes(reply.get(4..6)?.try_into().ok()?);
        let seq = u32::from_ne_bytes(reply.get(8..12)?.try_into().ok()?);
        let code = c_int::from_ne_bytes(reply.get(HEADER_LEN..HEADER_LEN + 4)?.try_into().ok()?);
        if kind != libc::NLMSG_ERROR as u16 || code == 0 {
            return None;
        }
        let subject = self.subjects.get(seq as usize).map_or("unknown message", String::as_str);
        Some(anyhow!("{subject}: {}", Errno::from_raw(-code)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_are_padded_and_nested() {
        let mut a = Attrs::default();
        a.nest(1, |a| {
            a.str(2, "ab").int(3, -2);
        })
        .bytes(4, &[7]);
        let want = [
            &20u16.to_ne_bytes()[..],
            &0x8001u16.to_ne_bytes(),
            &7u16.to_ne_bytes(),
            &2u16.to_ne_bytes(),
            b"ab\0\0",
            &8u16.to_ne_bytes(),
            &3u16.to_ne_bytes(),
            &[0xff, 0xff, 0xff, 0xfe],
            &5u16.to_ne_bytes(),
            &4u16.to_ne_bytes(),
            &[7, 0, 0, 0],
        ];
        assert_eq!(a.0, want.concat());
    }

    #[test]
    fn errors_name_the_rejected_message() {
        let mut batch = Batch::new();
        batch.push(libc::NFT_MSG_NEWSET, 0, "set a".into(), |_| {});
        let reply = |kind: c_int, seq: u32, code: c_int| {
            [&[0; 4][..], &(kind as u16).to_ne_bytes(), &[0; 2], &seq.to_ne_bytes(), &[0; 4], &code.to_ne_bytes()]
                .concat()
        };
        for (reply, want) in [
            (reply(libc::NLMSG_ERROR, 1, -libc::EEXIST), Some("set a: EEXIST: File exists")),
            (reply(libc::NLMSG_ERROR, 0, -libc::EPERM), Some("transaction: EPERM: Operation not permitted")),
            (reply(libc::NLMSG_ERROR, 9, -libc::EPERM), Some("unknown message: EPERM: Operation not permitted")),
            (reply(libc::NLMSG_ERROR, 1, 0), None),
            (reply(libc::NLMSG_NOOP, 1, -1), None),
            (vec![0; 7], None),
        ] {
            assert_eq!(batch.rejection(&reply).map(|e| e.to_string()).as_deref(), want);
        }
    }
}
