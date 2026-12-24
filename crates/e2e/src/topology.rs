//! The e2e topology, shared with the OpenTofu config (`tools/tofu/aws`) through
//! `tools/topology.json`. The README explains the layout and how segments and
//! NAT are modeled.

use std::sync::LazyLock;

use anyhow::{Context, Result};
use serde::Deserialize;

pub static TOPOLOGY: LazyLock<Topology> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../tools/topology.json")).expect("tools/topology.json is checked by tests")
});

#[derive(Deserialize)]
pub struct Topology {
    pub vpc_cidr: String,
    /// CIDR of every segment on AWS, which only OpenTofu uses.
    #[cfg(test)]
    pub segments: std::collections::BTreeMap<String, String>,
    pub nodes: Vec<Node>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    Nat,
    Worker,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::Nat => "nat",
            Role::Worker => "worker",
        }
    }
}

/// A worker without a public IP lives only in its segment and reaches the
/// internet through the NAT that serves that segment. Each NATed worker has its
/// own NAT (own public IP), so two NATed peers never share a NAT and
/// hairpinning cannot shortcut hole punching or relaying.
#[derive(Deserialize)]
pub struct Node {
    pub name: String,
    pub role: Role,
    /// Has a public IP on the public network.
    pub public: bool,
    #[serde(default)]
    pub cluster: String,
    /// A worker has an interface in this segment; a NAT serves it.
    pub segment: Option<String>,
    #[serde(default)]
    pub relay: bool,
    #[serde(default)]
    pub ingress: bool,
}

impl Topology {
    pub fn with_role(&self, role: Role) -> impl Iterator<Item = &Node> {
        self.nodes.iter().filter(move |n| n.role == role)
    }

    pub fn workers(&self) -> impl Iterator<Item = &Node> {
        self.with_role(Role::Worker)
    }

    /// The clusters in the order of their first worker.
    pub fn clusters(&self) -> Vec<&str> {
        let mut clusters: Vec<&str> = self.workers().map(|n| n.cluster.as_str()).collect();
        clusters.dedup();
        clusters
    }

    pub fn node(&self, name: &str) -> Result<&Node> {
        self.nodes.iter().find(|n| n.name == name).with_context(|| format!("no node {name}"))
    }

    /// The node that runs the control plane of a topology of machines.
    pub fn system(&self) -> &Node {
        self.with_role(Role::System).next().expect("checked by tests")
    }

    /// The NAT that serves the segment of a worker.
    pub fn nat_for(&self, worker: &Node) -> Option<&Node> {
        self.with_role(Role::Nat).find(|n| n.segment == worker.segment)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::net::Ipv4Addr;

    use super::*;

    /// The topology rules from CLAUDE.md ("Tests") and plan.md ("Discovery").
    #[test]
    fn rules() {
        let t = &*TOPOLOGY;
        let workers: Vec<&Node> = t.workers().collect();
        let natted: Vec<&Node> = workers.iter().copied().filter(|n| !n.public).collect();
        let of = |cluster: &str| workers.iter().copied().filter(|n| n.cluster == cluster).collect::<Vec<_>>();
        let clusters: BTreeSet<&str> = workers.iter().map(|n| n.cluster.as_str()).collect();
        let segments = |nodes: &[&Node]| nodes.iter().filter_map(|n| n.segment.clone()).collect::<BTreeSet<_>>();
        let nats: BTreeSet<&str> = natted.iter().filter_map(|n| Some(t.nat_for(n)?.name.as_str())).collect();
        let shares_segment =
            |a: &&Node| workers.iter().any(|b| a.segment.is_some() && a.segment == b.segment && a.cluster != b.cluster);

        let rules = [
            ("3 clusters x 2 workers", clusters.len() == 3 && clusters.iter().all(|c| of(c).len() == 2)),
            ("clusters lists every cluster once", t.clusters().len() == clusters.len()),
            ("one system node", t.with_role(Role::System).count() == 1),
            ("one cluster's workers on two segments", clusters.iter().any(|c| segments(&of(c)).len() == 2)),
            ("one segment shared by two clusters", workers.iter().any(shares_segment)),
            ("a worker with no private underlay", workers.iter().any(|n| n.segment.is_none())),
            ("two NATed workers in different segments", segments(&natted).len() >= 2),
            ("every NATed worker has its own NAT", nats.len() == natted.len()),
            (
                "one public relay per cluster",
                clusters.iter().all(|c| of(c).iter().filter(|n| n.relay && n.public).count() == 1),
            ),
            ("relays are public", t.nodes.iter().all(|n| !n.relay || n.public)),
            (
                "two public ingress nodes in different clusters",
                workers.iter().filter(|n| n.ingress && n.public).map(|n| &n.cluster).collect::<BTreeSet<_>>().len()
                    >= 2,
            ),
            (
                "every segment has at least two workers",
                t.segments.keys().all(|s| workers.iter().filter(|n| n.segment.as_ref() == Some(s)).count() >= 2),
            ),
            (
                "a NATed worker has a public node in its cluster",
                natted.iter().all(|n| of(&n.cluster).iter().any(|p| p.public)),
            ),
            ("unique names", t.nodes.iter().map(|n| &n.name).collect::<BTreeSet<_>>().len() == t.nodes.len()),
        ];
        for (rule, holds) in rules {
            assert!(holds, "{rule}");
        }
    }

    #[test]
    fn public_cidrs_are_everything_except_10() {
        #[derive(Deserialize)]
        struct Cidrs {
            public_cidrs: Vec<String>,
        }
        let cidrs: Cidrs = serde_json::from_str(include_str!("../../../tools/topology.json")).unwrap();
        let mut ranges: Vec<(u64, u64)> = cidrs
            .public_cidrs
            .iter()
            .map(|c| {
                let (address, len) = c.split_once('/').unwrap();
                let first = u64::from(address.parse::<Ipv4Addr>().unwrap().to_bits());
                (first, first + (1 << (32 - len.parse::<u32>().unwrap())))
            })
            .collect();
        ranges.sort_unstable();
        let mut gaps = Vec::new();
        let mut next = 0;
        for (first, end) in ranges {
            assert!(first >= next, "overlap at {}", Ipv4Addr::from_bits(first as u32));
            if first > next {
                gaps.push((next, first));
            }
            next = end;
        }
        assert_eq!(next, 1 << 32);
        assert_eq!(gaps, [(10 << 24, 11 << 24)]);
    }
}
