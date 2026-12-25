use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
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

/// How many queries and connections of one container are served at a time. Each
/// may hold a socket to an upstream for seconds, and the others need some too.
pub const MAX_QUERIES: usize = 256;

/// The queries and connections being served, by the host veth they came from.
#[derive(Clone, Default)]
pub struct Shares(Arc<Mutex<HashMap<u32, usize>>>);

/// Room for one query or connection.
pub struct Share(Shares, u32);

impl Shares {
    pub fn take(&self, veth: u32) -> Option<Share> {
        let mut shares = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let taken = shares.entry(veth).or_default();
        (*taken < MAX_QUERIES).then(|| {
            *taken += 1;
            Share(self.clone(), veth)
        })
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        let mut shares = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(taken) = shares.get_mut(&self.1) {
            *taken -= 1;
            if *taken == 0 {
                shares.remove(&self.1);
            }
        }
    }
}

/// Takes queries from the containers of the node to a [`Resolver`].
pub struct Server {
    pub resolver: Arc<Resolver>,
    pub endpoints: Endpoints,
}

impl Server {
    /// Answers queries until dropped.
    pub async fn serve(self, sockets: Sockets) {
        let Sockets { udp: [udp4, udp6], tcp: [tcp4, tcp6], peers } = sockets;
        let (server, peers, shares) = (Arc::new(self), Arc::new(peers), Shares::default());
        tokio::join!(
            server.serve_udp(udp4, &shares),
            server.serve_udp(udp6, &shares),
            server.serve_tcp(tcp4, &peers, &shares),
            server.serve_tcp(tcp6, &peers, &shares),
        );
    }

    async fn serve_udp(self: &Arc<Self>, socket: Udp, shares: &Shares) {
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
            // The container asks again.
            let Some(share) = shares.take(origin.ifindex) else { continue };
            let (server, socket, query) = (self.clone(), socket.clone(), buf[..n].to_vec());
            tasks.spawn(async move {
                let _share = share;
                let asker = server.asker(origin.ifindex, origin.peer.ip());
                if let Some(answer) = server.resolver.resolve(&query, asker, Transport::Udp).await
                    && let Err(e) = socket.send(&answer, &origin).await
                {
                    tracing::debug!(peer = %origin.peer, "dns answer: {e}");
                }
            });
        }
    }

    async fn serve_tcp(self: &Arc<Self>, listener: TcpListener, peers: &Arc<Peers>, shares: &Shares) {
        let mut tasks = JoinSet::new();
        loop {
            while tasks.try_join_next().is_some() {}
            match listener.accept().await {
                Ok((connection, peer)) => {
                    let (server, peers, shares) = (self.clone(), peers.clone(), shares.clone());
                    tasks.spawn(async move {
                        if let Err(e) = server.serve_connection(connection, peer, &peers, &shares).await {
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

    async fn serve_connection(
        &self,
        mut connection: TcpStream,
        peer: SocketAddr,
        peers: &Peers,
        shares: &Shares,
    ) -> Result<()> {
        // 0 is no interface.
        let veth = peers.veth(&connection).await.unwrap_or_else(|e| {
            tracing::debug!(%peer, "interface of a dns client: {e:#}");
            0
        });
        let Some(_share) = shares.take(veth) else { return Ok(()) };
        let asker = self.asker(veth, peer.ip());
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
