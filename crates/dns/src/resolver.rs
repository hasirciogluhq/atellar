use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, Result};
use arc_swap::ArcSwapOption;
use hickory_proto::op::{Edns, Message, MessageType, Metadata, OpCode, Query, ResponseCode};
use hickory_proto::rr::{Name, RData, Record, RecordType};
use hickory_proto::serialize::binary::{BinEncodable, BinEncoder};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::timeout;

use crate::records::{Addresses, Asker, Records};

/// Short: records follow containers that come and go.
const TTL: u32 = 5;
/// The largest UDP message the server accepts, as told to EDNS clients.
const MAX_UDP: u16 = 4096;
/// Bounds one upstream exchange.
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug)]
pub enum Transport {
    Udp,
    Tcp,
}

/// Answers names of the cluster domain and asks the upstreams for the others.
pub struct Resolver {
    pub domain: Name,
    pub upstreams: Vec<SocketAddr>,
    /// `None` until the first snapshot.
    pub records: ArcSwapOption<Records>,
}

impl Resolver {
    /// The answer to one query; `asker` is `None` when it is not a known
    /// container. `None` for what is not a query.
    pub async fn resolve(&self, query: &[u8], asker: Option<Asker>, transport: Transport) -> Option<Vec<u8>> {
        let request = Message::from_vec(query).ok().filter(|m| m.metadata.message_type == MessageType::Query)?;
        if let Some(answer) = self.answer(&request, asker) {
            let max = match transport {
                Transport::Udp => request.max_payload(),
                Transport::Tcp => u16::MAX,
            };
            return encode(&answer, max);
        }
        for upstream in &self.upstreams {
            match timeout(UPSTREAM_TIMEOUT, exchange(query, *upstream, transport)).await {
                Ok(Ok(answer)) => return Some(answer),
                Ok(Err(e)) => tracing::debug!(%upstream, "dns upstream: {e}"),
                Err(_) => tracing::debug!(%upstream, "dns upstream: timeout"),
            }
        }
        encode(&reply(&request, ResponseCode::ServFail), MAX_UDP)
    }

    /// Answers names of the cluster domain; `None` for names to forward.
    ///
    /// Unknown askers get REFUSED, since their namespace is unknown, but other
    /// names are forwarded for them: only processes on this node can reach the
    /// server (its addresses are local to the VRFs only), and they can reach
    /// the upstreams anyway.
    fn answer(&self, request: &Message, asker: Option<Asker>) -> Option<Message> {
        if request.metadata.op_code != OpCode::Query {
            return Some(reply(request, ResponseCode::NotImp));
        }
        let [query] = request.queries.as_slice() else { return Some(reply(request, ResponseCode::FormErr)) };
        if !self.domain.zone_of(query.name()) {
            return None;
        }
        let mut answer = reply(request, ResponseCode::NoError);
        answer.metadata.authoritative = true;
        if request.edns.is_some() {
            let mut edns = Edns::new();
            edns.set_max_payload(MAX_UDP);
            answer.set_edns(edns);
        }
        answer.metadata.response_code = match (asker, &*self.records.load()) {
            (None, _) => ResponseCode::Refused,
            (_, None) => ResponseCode::ServFail,
            (Some(asker), Some(records)) => match lookup(records, asker, &self.domain, query.name()) {
                None => ResponseCode::NXDomain,
                Some(addresses) => {
                    answer.answers = answers(query, addresses);
                    ResponseCode::NoError
                }
            },
        };
        Some(answer)
    }
}

fn lookup<'a>(records: &'a Records, asker: Asker, domain: &Name, name: &Name) -> Option<&'a Addresses> {
    let name = name.to_lowercase();
    let below = name.iter().count() - domain.iter().count();
    let labels = name.iter().take(below).map(str::from_utf8).collect::<Result<Vec<_>, _>>().ok()?;
    records.lookup(asker, &labels)
}

/// The records of the question's type; other types get none (NODATA).
fn answers(query: &Query, addresses: &Addresses) -> Vec<Record> {
    let record = |data| Record::from_rdata(query.name().clone(), TTL, data);
    match query.query_type() {
        RecordType::A => addresses.ipv4.iter().map(|&a| record(RData::A(a.into()))).collect(),
        RecordType::AAAA => addresses.ipv6.iter().map(|&a| record(RData::AAAA(a.into()))).collect(),
        _ => Vec::new(),
    }
}

fn reply(request: &Message, code: ResponseCode) -> Message {
    let mut reply = Message::response(request.metadata.id, request.metadata.op_code);
    reply.metadata = Metadata::response_from_request(&request.metadata);
    reply.metadata.response_code = code;
    reply.queries.clone_from(&request.queries);
    reply
}

/// Encodes a message with as many answers as fit into `max` bytes. The
/// truncation flag, set when some do not, tells the client to ask again over
/// TCP.
fn encode(message: &Message, max: u16) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(512);
    let mut encoder = BinEncoder::new(&mut bytes);
    encoder.set_max_size(max);
    match message.emit(&mut encoder) {
        Ok(()) => Some(bytes),
        Err(e) => {
            tracing::warn!("encode dns answer: {e}");
            None
        }
    }
}

/// Passes a query on as it is, over the transport it came on, so a truncated
/// UDP answer makes the client ask again over TCP.
async fn exchange(query: &[u8], upstream: SocketAddr, transport: Transport) -> Result<Vec<u8>> {
    match transport {
        Transport::Udp => {
            let any: IpAddr =
                if upstream.is_ipv4() { Ipv4Addr::UNSPECIFIED.into() } else { Ipv6Addr::UNSPECIFIED.into() };
            let socket = UdpSocket::bind((any, 0)).await?;
            socket.connect(upstream).await?;
            socket.send(query).await?;
            let mut buf = vec![0; u16::MAX.into()];
            loop {
                let n = socket.recv(&mut buf).await?;
                if answers_query(&buf[..n], query) {
                    buf.truncate(n);
                    return Ok(buf);
                }
            }
        }
        Transport::Tcp => {
            let mut connection = TcpStream::connect(upstream).await?;
            write_message(&mut connection, query).await?;
            let answer = read_message(&mut connection).await?;
            answers_query(&answer, query).then_some(answer).context("the answer is to another query")
        }
    }
}

/// Whether `answer` is a response with the query's ID.
fn answers_query(answer: &[u8], query: &[u8]) -> bool {
    const RESPONSE: u8 = 0x80;
    answer.len() >= 12 && answer[..2] == query[..2] && answer[2] & RESPONSE != 0
}

/// Reads one message of a TCP connection, which follows its length.
pub async fn read_message(connection: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut message = vec![0; connection.read_u16().await?.into()];
    connection.read_exact(&mut message).await?;
    Ok(message)
}

pub async fn write_message(connection: &mut TcpStream, message: &[u8]) -> io::Result<()> {
    let length = u16::try_from(message.len()).map_err(io::Error::other)?;
    connection.write_all(&[&length.to_be_bytes(), message].concat()).await
}
