//! How long the node may run what the Manager would replace elsewhere.
//!
//! The Manager grants the node a lease with every answer to a ping: it replaces
//! nothing earlier than the length of the lease after it got the ping. The node
//! counts from when it sent the ping and stops its containers a margin earlier,
//! so no clocks are compared and lost packets only make it stop too early.
//!
//! Without the Manager two things renew the lease:
//!
//! - A peer spoke for the node: the Manager heard of it through the peer.
//! - More than half of the cluster's nodes, this one included, have had no
//!   contact with the Manager for a while. The Manager replaces nothing while it
//!   is in contact with less than half of the nodes, so it is down or cut off
//!   itself.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use atellar_backbone::{Answer, Standing};
use nix::time::{ClockId, clock_gettime};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

/// The node stops its containers at two thirds of the lease, but at least this
/// long before its end: containers get 10 s to stop.
const MIN_MARGIN: Duration = Duration::from_secs(20);
/// The time without contact after which a node counts as one without the
/// Manager. It is longer than the time for which the Manager counts a node
/// after their last contact (10 s) and the age of an answer (`FRESH`) together.
const WITHOUT_MANAGER: Duration = Duration::from_secs(15);
/// How old the answers of peers may be.
const FRESH: Duration = Duration::from_secs(3);
/// The node asks its peers when the Manager is silent for this long, so that
/// they speak for it before the Manager takes away its traffic.
const ASK_AFTER: Duration = Duration::from_millis(1500);

pub struct Lease {
    /// The node's name.
    node: String,
    /// The last moment that renewed the lease; `None` before the first one.
    renewed: Option<Instant>,
    /// The time from there until the node is fenced.
    length: Duration,
    /// The last contact with the Manager, at most the start of the agent.
    manager: Instant,
    /// By peer: when the node last spoke for it.
    spoke_for: HashMap<String, Instant>,
    /// The nodes of the cluster.
    nodes: Vec<String>,
}

/// The lease as the next agent finds it. The clock is the one since boot, and
/// the file is gone after a boot.
#[derive(Serialize, Deserialize)]
struct Saved {
    renewed: Duration,
    length: Duration,
}

fn since_boot() -> Result<Duration> {
    Ok(clock_gettime(ClockId::CLOCK_BOOTTIME)?.into())
}

impl Lease {
    pub fn new(node: String, now: Instant) -> Self {
        Self {
            node,
            renewed: None,
            length: Duration::from_secs(40),
            manager: now,
            spoke_for: HashMap::new(),
            nodes: Vec::new(),
        }
    }

    /// Returns whether they changed.
    pub fn set_nodes(&mut self, nodes: Vec<String>) -> bool {
        let changed = self.nodes != nodes;
        self.nodes = nodes;
        changed
    }

    /// Goes on with the lease of the last agent. `running` tells whether
    /// containers run without a saved lease: those of an agent without leases.
    pub fn load(&mut self, path: &Path, running: bool, now: Instant) -> Result<()> {
        let saved = std::fs::read(path).ok().and_then(|saved| serde_json::from_slice::<Saved>(&saved).ok());
        match saved {
            Some(saved) => {
                (self.renewed, self.length) =
                    (now.checked_sub(since_boot()?.saturating_sub(saved.renewed)), saved.length);
            }
            None if running => self.renewed = Some(now),
            None => {}
        }
        Ok(())
    }

    pub fn save(&self, path: &Path, now: Instant) -> Result<()> {
        let Some(renewed) = self.renewed else { return Ok(()) };
        let saved = Saved { renewed: since_boot()?.saturating_sub(now - renewed), length: self.length };
        atellar_host::write_private(path, &serde_json::to_vec(&saved)?)
    }

    fn renew(&mut self, at: Option<Instant>) {
        self.renewed = self.renewed.max(at);
    }

    /// Takes the Manager's answer to a ping sent at `sent` that spoke for
    /// `peers`.
    pub fn granted(&mut self, sent: Instant, peers: &[String], lease: Duration, now: Instant) {
        self.manager = now;
        if lease.is_zero() {
            return;
        }
        self.renew(Some(sent));
        self.length = lease.saturating_sub(MIN_MARGIN.max(lease / 3));
        self.spoke_for.extend(peers.iter().map(|p| (p.clone(), sent)));
    }

    /// Takes the answers of the peers. They only prolong a lease: what ran here
    /// may run elsewhere after it ended.
    pub fn observe(&mut self, answers: &HashMap<String, Answer>, now: Instant) {
        self.spoke_for.retain(|_, at| now - *at < WITHOUT_MANAGER);
        if self.fenced(now) {
            return;
        }
        // Those of other clusters have another Manager.
        let answers: Vec<_> = self.nodes.iter().filter(|n| **n != self.node).filter_map(|n| answers.get(n)).collect();
        let spoken = answers.iter().filter_map(|a| Instant::from_std(a.asked).checked_sub(a.spoke_for_us?)).max();
        self.renew(spoken);
        let without =
            |a: &&&Answer| now.saturating_duration_since(a.asked.into()) <= FRESH && a.manager >= WITHOUT_MANAGER;
        let without = answers.iter().filter(without).count() + 1;
        if now - self.manager >= WITHOUT_MANAGER && 2 * without > self.nodes.len() && !self.nodes.is_empty() {
            self.renew(now.checked_sub(FRESH));
        }
    }

    /// Whether to ask the peers.
    pub fn asks(&self, now: Instant) -> bool {
        now - self.manager >= ASK_AFTER
    }

    pub fn standing(&self) -> Standing {
        let spoke_for = self.spoke_for.iter().map(|(peer, at)| (peer.clone(), at.into_std())).collect();
        Standing { manager: self.manager.into_std(), spoke_for }
    }

    /// Whether what the Manager may replace must stop.
    pub fn fenced(&self, now: Instant) -> bool {
        self.renewed.is_none_or(|at| now - at >= self.length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEASE: Duration = Duration::from_secs(60);

    /// What a peer says each second: whether it has the Manager and whether it
    /// speaks for the node; `None` when it does not answer.
    type Says = Option<(bool, bool)>;

    /// The second after the Manager's last answer in which a node is fenced.
    fn fenced_after(cluster: usize, peers: &[Says]) -> Option<u64> {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let name = |i: usize| format!("n{i}");
        let mut lease = Lease::new(name(0), start);
        lease.set_nodes((0..cluster).map(name).collect());
        lease.granted(at(0), &[], LEASE, at(0));
        (1..=600).find(|&secs| {
            let answer = |(has, speaks): (bool, bool)| Answer {
                asked: at(secs).into(),
                manager: if has { Duration::ZERO } else { Duration::from_secs(secs) },
                spoke_for_us: speaks.then_some(Duration::from_secs(1)),
            };
            let answers = peers.iter().enumerate();
            let answers = answers.filter_map(|(i, says)| Some((name(i + 1), answer((*says)?)))).collect();
            lease.observe(&answers, at(secs));
            lease.fenced(at(secs))
        })
    }

    #[test]
    fn fences_unless_it_is_safe() {
        let (with, without, speaks, silent) = (Some((true, false)), Some((false, false)), Some((true, true)), None);
        for (name, cluster, peers, want) in [
            ("isolated", 3, &[silent, silent][..], Some(40)),
            ("a single node", 1, &[], None),
            ("the Manager is down", 3, &[without, without], None),
            ("the Manager is down, one node too", 3, &[without, silent], None),
            ("a half without the Manager", 4, &[without, silent, silent], Some(40)),
            ("a majority without the Manager", 5, &[without, without, silent, silent], None),
            ("cut off from the Manager only", 3, &[speaks, silent], None),
            ("peers with the Manager that do not speak for it", 3, &[with, with], Some(40)),
            ("two nodes that see each other", 2, &[without], None),
            ("two nodes that do not", 2, &[silent], Some(40)),
            // A peer of another cluster does not count.
            ("others", 1, &[silent, speaks], None),
            ("others only", 2, &[silent, speaks], Some(40)),
        ] {
            assert_eq!(fenced_after(cluster, peers), want, "{name}");
        }
    }

    #[test]
    fn leases() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        for (lease, want) in [(40, 20), (60, 40), (300, 200)] {
            let mut l = Lease::new("n".into(), start);
            assert!(l.fenced(at(0)), "nothing is granted yet");
            l.granted(at(0), &[], Duration::ZERO, at(1));
            assert!(l.fenced(at(0)), "an answer without a lease");
            // The time of the ping counts, not that of the answer.
            l.granted(at(5), &["p".into()], Duration::from_secs(lease), at(8));
            assert_eq!((l.fenced(at(4 + want)), l.fenced(at(5 + want))), (false, true), "{lease}");
            // A late answer to an older ping takes nothing away.
            l.granted(at(3), &[], Duration::from_secs(lease), at(9));
            assert!(!l.fenced(at(4 + want)), "{lease}");
            let standing = l.standing();
            assert_eq!((standing.manager, standing.spoke_for["p"]), (at(9).into_std(), at(5).into_std()));
            assert_eq!((l.asks(at(10)), l.asks(at(11))), (false, true));
        }
    }

    #[test]
    fn goes_on_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lease.json");
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        for (running, want) in [(false, true), (true, false)] {
            let mut lease = Lease::new("n".into(), start);
            lease.load(&path, running, at(0)).unwrap();
            assert_eq!(lease.fenced(at(0)), want, "without a saved lease");
        }
        let mut lease = Lease::new("n".into(), start);
        lease.granted(at(0), &[], LEASE, at(0));
        lease.save(&path, at(30)).unwrap();
        let mut next = Lease::new("n".into(), at(30));
        next.load(&path, true, at(30)).unwrap();
        assert_eq!((next.fenced(at(38)), next.fenced(at(41))), (false, true));
        // Its own last contact is not known, so it claims none earlier than now.
        assert_eq!(next.standing().manager, at(30).into_std());
    }
}
