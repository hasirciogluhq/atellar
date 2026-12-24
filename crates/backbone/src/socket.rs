use std::io::{self, IoSlice, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::os::fd::AsRawFd;

use nix::cmsg_space;
use nix::errno::Errno;
use nix::libc;
use nix::sys::socket::{
    ControlMessage, ControlMessageOwned, MsgFlags, SockaddrIn, SockaddrIn6, SockaddrStorage, recvmsg, sendmsg,
    setsockopt, sockopt,
};
use tokio::io::Interest;
use tokio::net::UdpSocket;

/// A UDP socket on every address of the node that tells which one a packet was
/// sent to. Answers leave from that address: on a host with several addresses
/// the kernel would pick the source by route, and a NAT or prober in between
/// drops an answer from an address it did not send to.
///
/// It serves IPv4 and IPv6; addresses are never IPv4-mapped.
pub struct Socket {
    udp: UdpSocket,
    ipv6: bool,
}

/// What the first bytes of a buffer hold.
#[derive(Clone, Copy, Debug)]
pub struct Packet {
    pub len: usize,
    pub from: SocketAddr,
    /// The local address it was sent to.
    pub to: Option<IpAddr>,
    /// Set when the kernel joined several packets into one: the size of each,
    /// except the last, which may be shorter.
    pub segment: Option<u16>,
}

impl Socket {
    /// Listens on `port`, 0 for any.
    pub async fn bind(port: u16) -> io::Result<Self> {
        let (udp, ipv6) = match UdpSocket::bind((Ipv6Addr::UNSPECIFIED, port)).await {
            Ok(udp) => (udp, true),
            // A kernel without IPv6.
            Err(e) if e.raw_os_error() == Some(libc::EAFNOSUPPORT) => {
                (UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).await?, false)
            }
            Err(e) => return Err(e),
        };
        if ipv6 {
            setsockopt(&udp, sockopt::Ipv6RecvPacketInfo, &true)?;
        } else {
            setsockopt(&udp, sockopt::Ipv4PacketInfo, &true)?;
        }
        Ok(Self { udp, ipv6 })
    }

    /// Prepares for bulk traffic: the kernel may join packets of one sender,
    /// and queues more of them while the process is busy.
    pub fn set_bulk(&self) -> io::Result<()> {
        setsockopt(&self.udp, sockopt::UdpGroSegment, &true)?;
        Ok(setsockopt(&self.udp, sockopt::RcvBufForce, &(4 << 20))?)
    }

    #[cfg(test)]
    pub fn port(&self) -> u16 {
        self.udp.local_addr().unwrap().port()
    }

    pub async fn recv(&self, buf: &mut [u8]) -> io::Result<Packet> {
        self.udp.async_io(Interest::READABLE, || self.try_recv(buf)).await
    }

    fn try_recv(&self, buf: &mut [u8]) -> io::Result<Packet> {
        let mut control = cmsg_space!(libc::in6_pktinfo, i32);
        let mut data = [IoSliceMut::new(buf)];
        let message =
            recvmsg::<SockaddrStorage>(self.udp.as_raw_fd(), &mut data, Some(&mut control), MsgFlags::empty())?;
        let (mut to, mut segment) = (None, None);
        for control in message.cmsgs()? {
            match control {
                ControlMessageOwned::Ipv4PacketInfo(info) => {
                    to = Some(Ipv4Addr::from(info.ipi_addr.s_addr.to_ne_bytes()).into());
                }
                ControlMessageOwned::Ipv6PacketInfo(info) => {
                    to = Some(IpAddr::from(info.ipi6_addr.s6_addr).to_canonical());
                }
                ControlMessageOwned::UdpGroSegments(size) => segment = u16::try_from(size).ok(),
                _ => {}
            }
        }
        let from = message.address.as_ref().and_then(canonical).ok_or(Errno::EAFNOSUPPORT)?;
        Ok(Packet { len: message.bytes, from, to, segment })
    }

    /// Sends one packet, or several joined ones like those of
    /// [`Packet::segment`], from the local address `from`.
    pub async fn send(
        &self,
        data: &[u8],
        segment: Option<u16>,
        from: Option<IpAddr>,
        to: SocketAddr,
    ) -> io::Result<()> {
        match self.try_send(data, segment, from, to) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                self.udp.async_io(Interest::WRITABLE, || self.try_send(data, segment, from, to)).await
            }
            result => result,
        }
    }

    pub fn try_send(&self, data: &[u8], segment: Option<u16>, from: Option<IpAddr>, to: SocketAddr) -> io::Result<()> {
        // The interface is left to the route lookup: a set interface makes the
        // kernel send on-link when no route exists, which would hide a missing
        // backbone route.
        let source4 = |ip: Ipv4Addr| libc::in_pktinfo {
            ipi_ifindex: 0,
            ipi_spec_dst: libc::in_addr { s_addr: u32::from_ne_bytes(ip.octets()) },
            ipi_addr: libc::in_addr { s_addr: 0 },
        };
        let source6 = |ip: IpAddr| libc::in6_pktinfo {
            ipi6_addr: libc::in6_addr { s6_addr: mapped(ip).octets() },
            ipi6_ifindex: 0,
        };
        let info4 = from.and_then(|ip| if let IpAddr::V4(ip) = ip { Some(source4(ip)) } else { None });
        let info6 = from.map(source6);
        let mut control = Vec::with_capacity(2);
        if self.ipv6 {
            control.extend(info6.as_ref().map(ControlMessage::Ipv6PacketInfo));
        } else {
            control.extend(info4.as_ref().map(ControlMessage::Ipv4PacketInfo));
        }
        control.extend(segment.as_ref().map(ControlMessage::UdpGsoSegments));
        let (fd, data, flags) = (self.udp.as_raw_fd(), [IoSlice::new(data)], MsgFlags::empty());
        match to {
            SocketAddr::V4(to) if !self.ipv6 => sendmsg(fd, &data, &control, flags, Some(&SockaddrIn::from(to)))?,
            SocketAddr::V4(to) => {
                let to = SocketAddrV6::new(to.ip().to_ipv6_mapped(), to.port(), 0, 0);
                sendmsg(fd, &data, &control, flags, Some(&SockaddrIn6::from(to)))?
            }
            SocketAddr::V6(to) => sendmsg(fd, &data, &control, flags, Some(&SockaddrIn6::from(to)))?,
        };
        Ok(())
    }
}

fn mapped(ip: IpAddr) -> Ipv6Addr {
    match ip {
        IpAddr::V4(ip) => ip.to_ipv6_mapped(),
        IpAddr::V6(ip) => ip,
    }
}

fn canonical(addr: &SockaddrStorage) -> Option<SocketAddr> {
    if let Some(v4) = addr.as_sockaddr_in() {
        return Some(SocketAddrV4::from(*v4).into());
    }
    let v6 = SocketAddrV6::from(*addr.as_sockaddr_in6()?);
    Some(v6.ip().to_ipv4_mapped().map_or(v6.into(), |v4| SocketAddr::new(v4.into(), v6.port())))
}
