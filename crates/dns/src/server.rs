use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use atellar_datapath::Endpoints;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::records::Asker;
use crate::resolver::{Resolver, Transport, read_message, write_message};
use crate::socket::{Peers, Sockets, Udp};

/// Bounds the wait for a query on a TCP connection, and for its answer to be
/// taken.
const TCP_TIMEOUT: Duration = Duration::from_secs(2);
/// The wait after a socket error, such as too many open files.
const ERROR_PAUSE: Duration = Duration::from_millis(100);

/// Takes queries from the containers of the node to a [`Resolver`].
pub struct Server {
    pub resolver: Arc<Resolver>,
    pub endpoints: Endpoints,
}

impl Server {
    /// Answers queries until dropped.
    pub async fn serve(self, sockets: Sockets) {
        let Sockets { udp: [udp4, udp6], tcp: [tcp4, tcp6], peers } = sockets;
        let (server, peers) = (Arc::new(self), Arc::new(peers));
        tokio::join!(
            server.serve_udp(udp4),
            server.serve_udp(udp6),
            server.serve_tcp(tcp4, &peers),
            server.serve_tcp(tcp6, &peers),
        );
    }

    async fn serve_udp(self: &Arc<Self>, socket: Udp) {
        let socket = Arc::new(socket);
        let mut tasks = JoinSet::new();
        let mut buf = vec![0; u16::MAX.into()];
        loop {
            while tasks.try_join_next().is_some() {}
            let (n, origin) = match socket.recv(&mut buf).await {
                Ok(received) => received,
                Err(e) => {
                    tracing::warn!("dns receive: {e}");
                    sleep(ERROR_PAUSE).await;
                    continue;
                }
            };
            let (server, socket, query) = (self.clone(), socket.clone(), buf[..n].to_vec());
            tasks.spawn(async move {
                let asker = server.asker(origin.ifindex, origin.peer.ip());
                if let Some(answer) = server.resolver.resolve(&query, asker, Transport::Udp).await
                    && let Err(e) = socket.send(&answer, &origin).await
                {
                    tracing::debug!(peer = %origin.peer, "dns answer: {e}");
                }
            });
        }
    }

    async fn serve_tcp(self: &Arc<Self>, listener: TcpListener, peers: &Arc<Peers>) {
        let mut tasks = JoinSet::new();
        loop {
            while tasks.try_join_next().is_some() {}
            match listener.accept().await {
                Ok((connection, peer)) => {
                    let (server, peers) = (self.clone(), peers.clone());
                    tasks.spawn(async move {
                        if let Err(e) = server.serve_connection(connection, peer, &peers).await {
                            tracing::debug!(%peer, "dns connection: {e:#}");
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!("dns accept: {e}");
                    sleep(ERROR_PAUSE).await;
                }
            }
        }
    }

    async fn serve_connection(&self, mut connection: TcpStream, peer: SocketAddr, peers: &Peers) -> Result<()> {
        let asker = match peers.veth(&connection).await {
            Ok(veth) => self.asker(veth, peer.ip()),
            Err(e) => {
                tracing::debug!(%peer, "interface of a dns client: {e:#}");
                None
            }
        };
        loop {
            let query = timeout(TCP_TIMEOUT, read_message(&mut connection)).await??;
            let Some(answer) = self.resolver.resolve(&query, asker, Transport::Tcp).await else { return Ok(()) };
            timeout(TCP_TIMEOUT, write_message(&mut connection, &answer)).await??;
        }
    }

    /// The container behind host veth `ifindex` if `address` is its own. `None`
    /// for host processes and containers the agent has not registered yet.
    fn asker(&self, ifindex: u32, address: IpAddr) -> Option<Asker> {
        match self.endpoints.lookup(ifindex) {
            Ok(Some(e)) if address == e.ipv4 || address == e.ipv6 => Some(Asker { namespace: e.namespace_id, address }),
            Ok(_) => None,
            Err(e) => {
                tracing::warn!(ifindex, "endpoint lookup: {e:#}");
                None
            }
        }
    }
}
