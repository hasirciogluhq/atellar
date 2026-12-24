//! Flow records for the Hub.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use atellar_api::{timestamp, v1};
use atellar_datapath::{Flow, FlowKind, Reason};
use tokio::sync::mpsc;
use tokio::time::{Instant, interval};

use crate::network::NodeNetwork;

const EXPORT_EVERY: Duration = Duration::from_secs(10);
/// Flows without an end (UDP, or a record that was lost) are forgotten after
/// this long without traffic.
const IDLE_AFTER: Duration = Duration::from_secs(10 * 60);

#[derive(PartialEq, Eq, Hash)]
struct Key {
    ifindex: u32,
    proto: u8,
    src: SocketAddr,
    dst: SocketAddr,
    /// Of drops.
    reason: Option<u8>,
}

struct Totals {
    start: SystemTime,
    end: Option<SystemTime>,
    packets: u64,
    bytes: u64,
    /// The totals already exported.
    sent: (u64, u64),
    /// Why it was dropped.
    dropped: Option<Reason>,
    seen: Instant,
}

/// Turns the datapath's running totals and drop records into one record per
/// flow and export interval, carrying what happened in it.
#[derive(Default)]
struct FlowTable(HashMap<Key, Totals>);

impl FlowTable {
    fn add(&mut self, f: &Flow) {
        let dropped = (f.kind == FlowKind::DROP).then_some(f.reason);
        let key = Key { ifindex: f.ifindex, proto: f.proto, src: f.src, dst: f.dst, reason: dropped.map(|r| r.0) };
        let totals = self.0.entry(key).or_insert(Totals {
            start: f.start,
            end: None,
            packets: 0,
            bytes: 0,
            sent: (0, 0),
            dropped,
            seen: Instant::now(),
        });
        totals.seen = Instant::now();
        if dropped.is_some() {
            totals.packets += 1;
            totals.bytes += f.bytes;
        } else {
            (totals.packets, totals.bytes) = (f.packets, f.bytes);
        }
        if dropped.is_some() || f.kind == FlowKind::END {
            totals.end = Some(f.time);
        }
    }

    /// The records of the interval; ended flows are forgotten. `container`
    /// names the container (namespace, name) behind a host veth.
    fn export(
        &mut self,
        cluster: &str,
        node: &str,
        container: impl Fn(u32) -> Option<(String, String)>,
    ) -> Vec<v1::Flow> {
        let mut flows = Vec::new();
        self.0.retain(|key, totals| {
            let (packets, bytes) = totals.sent;
            if totals.packets > packets {
                let (namespace, container) = container(key.ifindex).unwrap_or_default();
                flows.push(v1::Flow {
                    start_time: timestamp(totals.start).into(),
                    end_time: totals.end.map(timestamp).into(),
                    cluster: cluster.to_owned(),
                    node: node.to_owned(),
                    namespace,
                    container,
                    src: key.src.ip().to_string(),
                    dst: key.dst.ip().to_string(),
                    src_port: key.src.port().into(),
                    dst_port: key.dst.port().into(),
                    protocol: match key.proto {
                        6 => v1::Protocol::Tcp,
                        17 => v1::Protocol::Udp,
                        _ => v1::Protocol::Unspecified,
                    }
                    .into(),
                    packets: totals.packets - packets,
                    bytes: totals.bytes.saturating_sub(bytes),
                    verdict: match totals.dropped {
                        Some(_) => v1::FlowVerdict::Dropped,
                        None => v1::FlowVerdict::Forwarded,
                    }
                    .into(),
                    drop_reason: totals.dropped.map(|r| r.to_string()).unwrap_or_default(),
                    ..Default::default()
                });
            }
            totals.sent = (totals.packets, totals.bytes);
            totals.end.is_none() && totals.seen.elapsed() < IDLE_AFTER
        });
        flows
    }
}

/// Exports the flow records of the node until an error.
pub async fn export(
    network: &NodeNetwork,
    cluster: &str,
    node: &str,
    messages: &mpsc::Sender<v1::AgentMessage>,
) -> Result<Infallible> {
    let mut records = network.flows().await?;
    let mut table = FlowTable::default();
    let mut tick = interval(EXPORT_EVERY);
    loop {
        tokio::select! {
            record = records.next() => table.add(&record?),
            _ = tick.tick() => {
                let flows = table.export(cluster, node, |ifindex| network.container(ifindex));
                if !flows.is_empty() {
                    let batch = v1::FlowBatch { flows, ..Default::default() };
                    // Best effort: dropped while the Manager is unreachable.
                    let _ = messages.try_send(v1::AgentMessage { msg: Some(batch.into()), ..Default::default() });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;

    fn flow(kind: FlowKind, packets: u64, bytes: u64) -> Flow {
        Flow {
            kind,
            reason: Reason::NONE,
            time: UNIX_EPOCH + Duration::from_secs(110),
            start: UNIX_EPOCH + Duration::from_secs(100),
            ifindex: 7,
            namespace_id: 7,
            proto: 6,
            src: "10.128.0.2:40000".parse().unwrap(),
            dst: "10.128.0.3:80".parse().unwrap(),
            packets,
            bytes,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn one_record_per_flow_and_interval() {
        use v1::FlowVerdict as Verdict;
        let dropped = Flow { reason: Reason::SPOOF, proto: 17, ..flow(FlowKind::DROP, 1, 100) };
        let mut table = FlowTable::default();
        for (name, records, want) in [
            (
                "start then update",
                vec![flow(FlowKind::START, 1, 60), flow(FlowKind::UPDATE, 10, 1000)],
                vec![(10, 1000, Verdict::Forwarded, "", false)],
            ),
            ("no traffic since the last export", vec![], vec![]),
            (
                "only the difference",
                vec![flow(FlowKind::UPDATE, 15, 1500)],
                vec![(5, 500, Verdict::Forwarded, "", false)],
            ),
            ("end", vec![flow(FlowKind::END, 16, 1560)], vec![(1, 60, Verdict::Forwarded, "", true)]),
            ("drops count packets", vec![dropped, dropped], vec![(2, 200, Verdict::Dropped, "spoof", true)]),
        ] {
            for record in &records {
                table.add(record);
            }
            let flows = table.export("eu", "n1", |i| (i == 7).then(|| ("web".into(), "api-1".into())));
            let got: Vec<_> = flows
                .iter()
                .map(|f| {
                    assert_eq!((f.container.as_str(), f.src_port, f.dst.as_str()), ("api-1", 40000, "10.128.0.3"));
                    (f.packets, f.bytes, f.verdict.as_known().unwrap(), f.drop_reason.as_str(), f.end_time.is_set())
                })
                .collect();
            assert_eq!(got, want, "{name}");
        }
        assert!(table.0.is_empty(), "ended and dropped flows are kept");

        table.add(&flow(FlowKind::START, 1, 60));
        table.export("eu", "n1", |_| None);
        assert_eq!(table.0.len(), 1);
        tokio::time::advance(IDLE_AFTER).await;
        table.export("eu", "n1", |_| None);
        assert!(table.0.is_empty(), "an idle flow is kept");
    }
}
