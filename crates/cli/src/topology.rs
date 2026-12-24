use std::convert::Infallible;
use std::time::Duration;

use anyhow::Result;
use atellar_api::{MessageField, v1};
use clap::Subcommand;

use crate::Env;
use crate::kinds::{self, kind};
use crate::print::{TIME, enum_name, local, yes_no};
use crate::spec::{self, List, optional_enum};

kind!(Segment: "segments", SegmentVerb, segments {
    list_segments, watch_segments, get get_segment, update update_segment
}, |s| {
    "NAME": s.meta.name,
    "CLUSTER": s.cluster,
    "CIDR": s.cidr,
    "TRUSTED": yes_no(s.trusted),
    "NODES": s.nodes.join(","),
});

#[derive(Subcommand)]
pub enum SegmentVerb {
    /// Send traffic inside a segment without WireGuard (only for private networks you trust)
    Trust {
        name: String,
        #[arg(value_name = "true|false")]
        trusted: String,
    },
}

impl kinds::Verb for SegmentVerb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let SegmentVerb::Trust { name, trusted } = self;
        env.update("", &name, |s: &mut v1::Segment| {
            s.trusted = trusted == "true";
            Ok(())
        })
        .await
    }
}

kind!(Path: "paths", PathVerb, paths { list_paths, watch_paths, get get_path, update update_path }, |p| {
    "NAME": p.meta.name,
    "A": p.node_a,
    "B": p.node_b,
    "TYPE": enum_name(p.r#type),
    "RELAY": p.relay,
    "UP": yes_no(p.up),
    "RTT": rtt(p.rtt_micros),
});

/// A measured round trip time like "850µs" or "1.234ms"; none is empty.
fn rtt(micros: i64) -> String {
    if micros > 0 { format!("{:?}", Duration::from_micros(micros as u64)) } else { String::new() }
}

#[derive(Subcommand)]
pub enum PathVerb {
    /// Pin a path type or relay, forbid relays, or disable a path
    Override {
        name: String,
        /// path type: underlay, wireguard-underlay, wireguard-direct or wireguard-relay
        #[arg(long, value_parser = optional_enum::<v1::PathType>)]
        pin: v1::PathType,
        /// relay node to use
        #[arg(long)]
        relay: String,
        /// relay nodes never to use
        #[arg(long, value_parser = spec::list)]
        forbid_relay: Vec<List>,
        /// no traffic between the two nodes
        #[arg(long)]
        disable: bool,
        /// remove the override
        #[arg(long)]
        clear: bool,
    },
}

impl kinds::Verb for PathVerb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let PathVerb::Override { name, pin, relay, forbid_relay, disable, clear } = self;
        let wanted = if clear {
            MessageField::none()
        } else {
            v1::PathOverride {
                pin: pin.into(),
                relay,
                forbid_relays: forbid_relay.concat(),
                disabled: disable,
                ..Default::default()
            }
            .into()
        };
        env.update("", &name, |p: &mut v1::Path| {
            p.r#override = wanted.clone();
            Ok(())
        })
        .await
    }
}

kind!(Event: namespaced "events", Infallible, events { list_events, watch_events }, |e| {
    "LAST": e.last_time.as_option().map(|t| local(t, TIME)).unwrap_or_default(),
    "TYPE": e.r#type,
    "REASON": e.reason,
    "OBJECT": e.object,
    "COUNT": e.count,
    "MESSAGE": e.message,
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_times() {
        for (micros, want) in [(0, ""), (850, "850µs"), (1000, "1ms"), (1234, "1.234ms"), (1_500_000, "1.5s")] {
            assert_eq!(rtt(micros), want);
        }
    }
}
