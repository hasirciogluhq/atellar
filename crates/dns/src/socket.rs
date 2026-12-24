use std::io::{self, IoSlice, IoSliceMut};
use std::net::{IpAddr, SocketAddr};
use std::os::fd::AsRawFd;

use anyhow::{Context, Result, bail};
use atellar_endpoint::{DNS4, DNS6};
use futures::TryStreamExt;
use nix::libc;
use nix::net::if_::if_nametoindex;
use nix::sys::socket::{
    ControlMessage, ControlMessageOwned, MsgFlags, SockaddrStorage, recvmsg, sendmsg, setsockopt, sockopt,
};
use rtnetlink::RouteMessageBuilder;
use rtnetlink::packet_route::route::RouteAttribute;
use socket2::{Domain, SockRef, Socket, Type};
use tokio::io::Interest;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio_util::task::AbortOnDropHandle;

const PORT: u16 = 53;
/// Pending TCP connections.
const BACKLOG: i32 = 1024;

/// UDP and TCP sockets on both addresses, and what finds TCP peers.
pub struct Sockets {
    pub udp: [Udp; 2],
    pub tcp: [TcpListener; 2],
    pub peers: Peers,
}

impl Sockets {
    /// Opens them in the network namespace of the calling thread.
    pub fn open() -> Result<Self> {
        let addrs: [IpAddr; 2] = [DNS4.into(), DNS6.into()];
        let [udp4, udp6] = addrs.map(Udp::bind);
        let [tcp4, tcp6] = addrs.map(|ip| {
            let socket = bind(ip, Type::STREAM)?;
            socket.listen(BACKLOG)?;
            anyhow::Ok(TcpListener::from_std(socket.into())?)
        });
        Ok(Self { udp: [udp4?, udp6?], tcp: [tcp4?, tcp6?], peers: Peers::open()? })
    }
}

/// Binds 169.254.1.53 or fd00:a7e1::53 in the default VRF although only the
/// VRF devices have them. With udp/tcp_l3mdev_accept=1 the sockets then get
/// the queries of every VRF.
fn bind(ip: IpAddr, ty: Type) -> Result<Socket> {
    let socket = Socket::new(Domain::for_address((ip, PORT).into()), ty.nonblocking(), None)?;
    if ip.is_ipv4() {
        socket.set_freebind_v4(true)?;
    } else {
        socket.set_freebind_v6(true)?;
    }
    if ty == Type::STREAM {
        // A restart does not wait for old connections to time out.
        socket.set_reuse_address(true)?;
    }
    socket.bind(&SocketAddr::from((ip, PORT)).into()).with_context(|| format!("listen on {ip} port {PORT}"))?;
    Ok(socket)
}

/// A socket that knows the interface a query arrived on and the address it was
/// sent to, and answers from that address through that interface, so the reply
/// is routed in the asker's VRF. For queries from a VRF the kernel reports the
/// VRF slave (the container's host veth), not the VRF device.
pub struct Udp(UdpSocket);

/// Where a query came from.
#[derive(Clone, Copy)]
pub struct Origin {
    pub peer: SocketAddr,
    pub ifindex: u32,
    info: PacketInfo,
}

#[derive(Clone, Copy)]
enum PacketInfo {
    V4(libc::in_pktinfo),
    V6(libc::in6_pktinfo),
}

impl Udp {
    fn bind(ip: IpAddr) -> Result<Self> {
        let socket = bind(ip, Type::DGRAM)?;
        if ip.is_ipv4() {
            setsockopt(&socket, sockopt::Ipv4PacketInfo, &true)?;
        } else {
            setsockopt(&socket, sockopt::Ipv6RecvPacketInfo, &true)?;
        }
        Ok(Self(UdpSocket::from_std(socket.into())?))
    }

    pub async fn recv(&self, buf: &mut [u8]) -> io::Result<(usize, Origin)> {
        self.0
            .async_io(Interest::READABLE, || {
                let mut control = nix::cmsg_space!(libc::in6_pktinfo);
                let mut iov = [IoSliceMut::new(buf)];
                let msg =
                    recvmsg::<SockaddrStorage>(self.0.as_raw_fd(), &mut iov, Some(&mut control), MsgFlags::empty())?;
                let info = msg.cmsgs()?.find_map(|c| match c {
                    ControlMessageOwned::Ipv4PacketInfo(i) => Some((PacketInfo::V4(i), i.ipi_ifindex as u32)),
                    ControlMessageOwned::Ipv6PacketInfo(i) => Some((PacketInfo::V6(i), i.ipi6_ifindex)),
                    _ => None,
                });
                let peer = msg.address.as_ref().and_then(socket_addr);
                let (Some((info, ifindex)), Some(peer)) = (info, peer) else {
                    return Err(io::Error::other("datagram without its origin"));
                };
                Ok((msg.bytes, Origin { peer, ifindex, info }))
            })
            .await
    }

    pub async fn send(&self, data: &[u8], to: &Origin) -> io::Result<()> {
        let peer = SockaddrStorage::from(to.peer);
        let info = match to.info {
            // The source address and interface of the answer.
            PacketInfo::V4(i) => PacketInfo::V4(libc::in_pktinfo { ipi_spec_dst: i.ipi_addr, ..i }),
            info => info,
        };
        let control = match &info {
            PacketInfo::V4(i) => ControlMessage::Ipv4PacketInfo(i),
            PacketInfo::V6(i) => ControlMessage::Ipv6PacketInfo(i),
        };
        let send =
            || Ok(sendmsg(self.0.as_raw_fd(), &[IoSlice::new(data)], &[control], MsgFlags::empty(), Some(&peer))?);
        self.0.async_io(Interest::WRITABLE, send).await?;
        Ok(())
    }
}

fn socket_addr(addr: &SockaddrStorage) -> Option<SocketAddr> {
    let v4 = addr.as_sockaddr_in().map(|a| SocketAddr::V4((*a).into()));
    v4.or_else(|| addr.as_sockaddr_in6().map(|a| SocketAddr::V6((*a).into())))
}

/// Finds the host veth a TCP connection came from. An accepted socket only
/// knows the VRF: tcp_l3mdev_accept binds it to the VRF device. Addresses are
/// unique inside a routing domain and the agent routes each container's /32
/// and /128 to its veth, so the route to the peer in that VRF names the veth.
pub struct Peers {
    routes: rtnetlink::RouteHandle,
    _connection: AbortOnDropHandle<()>,
}

impl Peers {
    fn open() -> Result<Self> {
        let (connection, handle, _) = rtnetlink::new_connection().context("rtnetlink")?;
        Ok(Self { routes: handle.route(), _connection: AbortOnDropHandle::new(tokio::spawn(connection)) })
    }

    pub async fn veth(&self, connection: &TcpStream) -> Result<u32> {
        let Some(vrf) = SockRef::from(connection).device()? else { bail!("not from a VRF") };
        let vrf = if_nametoindex(vrf.as_slice())?;
        let peer = connection.peer_addr()?.ip();
        let query = RouteMessageBuilder::<IpAddr>::new()
            .destination_prefix(peer, if peer.is_ipv4() { 32 } else { 128 })?
            .output_interface(vrf)
            .build();
        let route = Box::pin(self.routes.get(query).execute()).try_next().await?.context("no route")?;
        let veth = route.attributes.iter().find_map(|a| if let RouteAttribute::Oif(i) = a { Some(*i) } else { None });
        veth.context("route without an interface")
    }
}
