//! The flow and drop records of the data plane.

use std::{
    net::SocketAddr,
    os::fd::AsFd as _,
    time::{Duration, SystemTime},
};

use anyhow::Context as _;
use atellar_datapath_abi::FlowRecord;
use aya::maps::{Map, MapData, RingBuf};
use nix::time::{ClockId, clock_gettime};
use tokio::io::unix::AsyncFd;

use crate::{Datapath, FlowKind, Reason};

/// A flow or drop record. Flows are tracked in the container's sending
/// direction; drop records count the one dropped packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flow {
    pub kind: FlowKind,
    /// Drops only.
    pub reason: Reason,
    pub time: SystemTime,
    pub start: SystemTime,
    /// The device the packet was seen on.
    pub ifindex: u32,
    /// 0 when unknown.
    pub namespace_id: u32,
    pub proto: u8,
    pub src: SocketAddr,
    pub dst: SocketAddr,
    pub packets: u64,
    pub bytes: u64,
}

/// The reader of the flow records. A record goes to one reader only.
pub struct Flows {
    ring: AsyncFd<RingBuf<MapData>>,
    /// The time of CLOCK_MONOTONIC 0, which the records count from.
    boot: SystemTime,
}

impl Datapath {
    /// Opens the flow records; needs a tokio runtime.
    pub fn flows(&self) -> anyhow::Result<Flows> {
        let Some(Map::RingBuf(map)) = self.programs.map("flows") else { anyhow::bail!("no ring buffer flows") };
        let map = MapData::from_fd(map.fd().as_fd().try_clone_to_owned()?)?;
        let ring = RingBuf::try_from(Map::from_map_data(map)?)?;
        let monotonic = Duration::from(clock_gettime(ClockId::CLOCK_MONOTONIC)?);
        // SAFETY: the ring buffer owns its descriptor and never changes it.
        let ring = unsafe { AsyncFd::register(ring)? };
        Ok(Flows { ring, boot: SystemTime::now() - monotonic })
    }
}

impl Flows {
    /// Waits for the next record. Cancel safe.
    pub async fn next(&mut self) -> anyhow::Result<Flow> {
        loop {
            let mut ready = self.ring.readable_mut().await?;
            if let Some(item) = ready.get_inner_mut().next() {
                let (record, _) = item.split_first_chunk().context("short flow record")?;
                return Ok(flow(record, self.boot));
            }
            ready.clear_ready();
        }
    }
}

fn flow(record: &[u8; size_of::<FlowRecord>()], boot: SystemTime) -> Flow {
    // SAFETY: a record is plain integers, any bytes are valid.
    let r: FlowRecord = unsafe { std::mem::transmute_copy(record) };
    Flow {
        kind: r.kind,
        reason: r.reason,
        time: boot + Duration::from_nanos(r.time),
        start: boot + Duration::from_nanos(r.start),
        ifindex: r.ifindex,
        namespace_id: r.namespace_id,
        proto: r.proto,
        src: SocketAddr::new(r.saddr.into(), u16::from_be(r.sport)),
        dst: SocketAddr::new(r.daddr.into(), u16::from_be(r.dport)),
        packets: r.packets,
        bytes: r.bytes,
    }
}
