//! Which nodes are there (pure).
//!
//! A node may run what this Manager would replace until the lease ends that it
//! got with the answer to a ping. While the Manager is silent it also goes on if
//! more than half of the cluster's nodes had no contact with the Manager for
//! 15 s. So a node is lost only when both hold for the whole length of its lease:
//! nobody spoke for it, and this Manager was in contact with at least half of the
//! nodes at any time. The two sides cannot both have their share: they would have
//! a node in common.

use std::collections::HashMap;
use std::time::Duration;

use atellar_api::v1::{self, FailurePolicy, NodeState};
use tokio::time::Instant;

/// The lease when the cluster does not set one.
pub const DEFAULT_LEASE: Duration = Duration::from_secs(60);
/// A node silent for this long is not ready, unless the Manager doubts itself.
const SILENT_AFTER: Duration = Duration::from_secs(3);
/// The same when less than half of the nodes are heard, so that a short break
/// of the Manager's own link is no storm, or after it started, when they come
/// back to it.
const DOUBTFUL_AFTER: Duration = Duration::from_secs(15);
/// A node counts as in contact this long after the Manager sent the last answer
/// that is known to have arrived.
const COUNTED_WITHIN: Duration = Duration::from_secs(5);
/// Between two looks at the nodes further apart than this, anything may have
/// happened. Together with `COUNTED_WITHIN` it is less than the time after which
/// a node counts itself as without the Manager.
const MAX_GAP: Duration = Duration::from_secs(5);
/// How long the list of the cluster's nodes may take to a node.
const LIST_DELAY: Duration = Duration::from_secs(10);

/// What the Manager knows about its nodes.
pub struct Liveness {
    started: Instant,
    checked: Instant,
    nodes: HashMap<String, Contact>,
}

struct Contact {
    heard: Option<Instant>,
    /// The last time a peer spoke for it.
    spoken_for: Option<Instant>,
    /// When the last answer was sent that arrived.
    answered: Option<Instant>,
    /// The last moment at which it could have gone on without this Manager.
    doubt: Instant,
}

/// A node as the cluster has it.
pub struct Member<'a> {
    pub name: &'a str,
    pub state: NodeState,
    /// The time since it joined.
    pub age: Duration,
    /// The time since its last report, at least.
    pub reported: Duration,
    /// The longest lease it may hold.
    pub lease: Duration,
}

/// What follows for a node.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Verdict {
    pub state: NodeState,
    /// Not even its peers reach it.
    pub unreachable: bool,
}

impl Liveness {
    pub fn new(now: Instant) -> Self {
        Self { started: now, checked: now, nodes: HashMap::new() }
    }

    fn contact(&mut self, node: &str) -> &mut Contact {
        if !self.nodes.contains_key(node) {
            let doubt = self.checked;
            self.nodes.insert(node.to_owned(), Contact { heard: None, spoken_for: None, answered: None, doubt });
        }
        self.nodes.get_mut(node).expect("just inserted")
    }

    pub fn heard(&mut self, node: &str, now: Instant) {
        self.contact(node).heard = Some(now);
    }

    /// Takes a ping. `answered` is when the last answer was sent that reached the
    /// node. Returns whether the node may get a lease: a node that does not get
    /// the answers stops its containers, so its pings alone keep nothing.
    pub fn ping(&mut self, node: &str, answered: Option<Instant>, peers: &[String], now: Instant) -> bool {
        let contact = self.contact(node);
        contact.answered = contact.answered.max(answered);
        let arrive = answered.is_some_and(|at| now - at <= COUNTED_WITHIN);
        if arrive {
            contact.heard = Some(now);
            for peer in peers {
                self.contact(peer).spoken_for = Some(now);
            }
        }
        arrive
    }

    pub fn forget(&mut self, node: &str) {
        self.nodes.remove(node);
    }

    /// Looks at the nodes; called at least every few seconds.
    pub fn check<'a>(&mut self, mut members: Vec<Member<'a>>, now: Instant) -> Vec<(&'a str, Verdict)> {
        let gap = now - self.checked > MAX_GAP;
        self.checked = now;
        members.sort_by_key(|m| std::cmp::Reverse(m.age));
        let age = |at: Option<Instant>| at.map_or(Duration::MAX, |at| now - at);
        let mut counted = 0;
        // Whether half of the oldest nodes are in contact, by how many they are.
        let halves: Vec<bool> = (1..)
            .zip(&members)
            .map(|(len, m)| {
                let contact = self.nodes.get(m.name);
                counted += usize::from(age(contact.and_then(|c| c.answered)) <= COUNTED_WITHIN);
                2 * counted >= len
            })
            .collect();
        // Two pings after another do not get lost at many nodes at once.
        let heard = members
            .iter()
            .filter(|m| age(self.nodes.get(m.name).and_then(|c| c.heard)) < SILENT_AFTER - Duration::from_secs(1));
        let sure = 2 * heard.count() >= members.len() && now - self.started >= DOUBTFUL_AFTER;
        let silent_after = if sure { SILENT_AFTER } else { DOUBTFUL_AFTER };

        let mut verdicts = Vec::new();
        for m in &members {
            let started = self.started;
            let contact = self.contact(m.name);
            // The node knows the cluster as it was at its last contact, or with
            // some of the nodes that joined since.
            let known = age(contact.answered).min(m.reported).saturating_add(LIST_DELAY);
            let known = members.iter().take_while(|o| o.age >= known).count();
            if gap || halves[known.saturating_sub(1)..].iter().any(|half| !half) {
                contact.doubt = now;
            }
            let since = |at: Option<Instant>| now - at.unwrap_or(started);
            let (heard, spoken) = (since(contact.heard), since(contact.heard.max(contact.spoken_for)));
            let state = if heard < silent_after.min(m.age) {
                // One that was not heard yet stays what it was.
                if contact.heard.is_some() { NodeState::Ready } else { m.state }
            } else if spoken.min(now - contact.doubt) < m.lease {
                NodeState::NotReady
            } else {
                NodeState::Lost
            };
            let unreachable = state != NodeState::Ready && spoken >= silent_after;
            verdicts.push((m.name, Verdict { state, unreachable }));
        }
        verdicts
    }
}

/// Whether a container on a lost node is recreated elsewhere: workload replicas
/// and standalone containers unless they ask to stay; those of DaemonSets never
/// move.
pub fn movable(c: &v1::Container) -> bool {
    c.failure_policy != FailurePolicy::Stay
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::net::Ipv4Addr;

    use atellar_agent::testing::{Lease, Standings};
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    use super::*;

    const LEASE: Duration = Duration::from_secs(60);
    const STEP: Duration = Duration::from_millis(500);
    /// Stands for the Manager in [`Links`].
    const MANAGER: usize = usize::MAX;

    /// Whether a packet gets from one to the other at some second.
    type Links<'a> = dyn Fn(u64, usize, usize) -> bool + 'a;

    struct Node {
        lease: Lease,
        /// Its pings by ID: when they were sent and for whom they spoke.
        pings: Vec<(Instant, Vec<String>)>,
        /// The last ping that was answered.
        answered: Option<usize>,
        standings: Standings,
        /// When the Manager answered its pings.
        pongs: HashMap<usize, Instant>,
    }

    /// A cluster with the real rules of both sides over a network that loses
    /// what `links` says. A new Manager takes over in the seconds of
    /// `restarts`.
    struct Cluster<'a> {
        start: Instant,
        nodes: Vec<Node>,
        manager: Liveness,
        states: Vec<Verdict>,
        links: &'a Links<'a>,
        restarts: &'a [u64],
    }

    fn name(i: usize) -> String {
        format!("n{i}")
    }

    impl<'a> Cluster<'a> {
        fn new(size: usize, links: &'a Links<'a>, restarts: &'a [u64]) -> Self {
            let start = Instant::now();
            let address = |i| Ipv4Addr::new(100, 64, 0, i as u8);
            let node = |i| {
                let standings = Standings::default();
                standings.set_peers((0..size).filter(|p| *p != i).map(|p| (address(p), name(p))).collect());
                let mut lease = Lease::new(name(i), start);
                lease.set_nodes((0..size).map(name).collect());
                Node { lease, pings: Vec::new(), answered: None, standings, pongs: HashMap::new() }
            };
            let ready = Verdict { state: NodeState::Ready, unreachable: false };
            Self {
                start,
                nodes: (0..size).map(node).collect(),
                manager: Liveness::new(start),
                states: vec![ready; size],
                links,
                restarts,
            }
        }

        /// Half a second of everybody.
        fn step(&mut self, step: u64) {
            let now = self.start + STEP * step as u32;
            let second = step / 2;
            let up = |from, to| (self.links)(second, from, to);
            for i in 0..self.nodes.len() {
                self.nodes[i].standings.set_own(self.nodes[i].lease.standing());
                if self.nodes[i].lease.asks(now) {
                    let fenced = self.nodes[i].lease.fenced(now);
                    for (ip, packet) in self.nodes[i].standings.ask(fenced, now.into_std()) {
                        let peer = usize::from(ip.octets()[3]);
                        let from = |i| Ipv4Addr::new(100, 64, 0, i as u8);
                        let asked = up(i, peer).then_some(&self.nodes[peer].standings);
                        let answer = asked.and_then(|peer| peer.answer(&packet, from(i), now.into_std()));
                        if let Some(answer) = answer.filter(|_| up(peer, i)) {
                            self.nodes[i].standings.receive(&answer, ip);
                        }
                    }
                }
                let node = &mut self.nodes[i];
                node.lease.observe(&node.standings.answers(), now);
                if step % 2 == 1 {
                    continue;
                }
                let peers = node.standings.askers(now.into_std() - Duration::from_secs(2));
                node.pings.push((now, peers.clone()));
                if !up(i, MANAGER) {
                    continue;
                }
                let id = node.pings.len() - 1;
                let arrived = node.answered.and_then(|id| node.pongs.get(&id).copied());
                let granted = self.manager.ping(&name(i), arrived, &peers, now);
                node.pongs.insert(id, now);
                if up(MANAGER, i) {
                    node.answered = Some(id);
                    node.lease.granted(now, &peers, if granted { LEASE } else { Duration::ZERO }, now);
                }
            }
            if self.restarts.contains(&second) && step.is_multiple_of(2) {
                self.manager = Liveness::new(now);
                for node in &mut self.nodes {
                    (node.pongs, node.answered) = (HashMap::new(), None);
                }
            }
            // A Manager without links is down.
            if (0..self.nodes.len()).any(|i| up(MANAGER, i) || up(i, MANAGER)) {
                let names: Vec<_> = (0..self.nodes.len()).map(name).collect();
                let members = names.iter().zip(&self.states).map(|(name, verdict)| Member {
                    name,
                    state: verdict.state,
                    age: Duration::from_secs(1000),
                    reported: Duration::ZERO,
                    lease: LEASE,
                });
                let verdicts: HashMap<_, _> = self.manager.check(members.collect(), now).into_iter().collect();
                self.states = names.iter().map(|n| verdicts[n.as_str()]).collect();
            }
            for (i, node) in self.nodes.iter().enumerate() {
                let lost = self.states[i].state == NodeState::Lost;
                assert!(!lost || node.lease.fenced(now), "n{i} runs and is replaced in second {second}");
            }
        }
    }

    /// The first seconds in which something is so.
    #[derive(Debug, Default, PartialEq)]
    struct Seen {
        not_ready: Option<u64>,
        unreachable: Option<u64>,
        fenced: Option<u64>,
        lost: Option<u64>,
    }

    const CUT: u64 = 100;

    /// What becomes of node 0 after the links change in second [`CUT`].
    fn after_cut(size: usize, restarts: &[u64], links: &dyn Fn(usize, usize) -> bool) -> Seen {
        let links = |second, from, to| second < CUT || links(from, to);
        let mut cluster = Cluster::new(size, &links, restarts);
        let mut seen = Seen::default();
        for step in 0..2 * (CUT + 300) {
            cluster.step(step);
            let after = (step / 2).checked_sub(CUT);
            let Verdict { state, unreachable } = cluster.states[0];
            let now = cluster.start + STEP * step as u32;
            for (seen, is) in [
                (&mut seen.not_ready, state == NodeState::NotReady),
                (&mut seen.unreachable, unreachable),
                (&mut seen.fenced, cluster.nodes[0].lease.fenced(now)),
                (&mut seen.lost, state == NodeState::Lost),
            ] {
                if is && step > 4 && seen.is_none() {
                    *seen = after;
                }
            }
        }
        seen
    }

    #[test]
    fn nodes_and_managers_agree() {
        let within = |set: &[usize], from, to| set.contains(&from) == set.contains(&to);
        type Case<'a> = (&'a str, usize, &'a [u64], &'a dyn Fn(usize, usize) -> bool, [Option<u64>; 4]);
        let cases: [Case; 12] = [
            ("nothing", 3, &[], &|_, _| true, [None; 4]),
            ("node isolated", 3, &[], &|a, b| a != 0 && b != 0, [Some(2), Some(2), Some(39), Some(59)]),
            ("one of two isolated", 2, &[], &|a, b| a != 0 && b != 0, [Some(2), Some(2), Some(39), Some(59)]),
            ("a single node cut off", 1, &[], &|_, _| false, [None; 4]),
            (
                "cut off from the Manager only",
                3,
                &[],
                &|a, b| (a, b) != (0, MANAGER) && (a, b) != (MANAGER, 0),
                [Some(2), None, None, None],
            ),
            ("pings get lost", 3, &[], &|a, b| (a, b) != (0, MANAGER), [Some(2), None, None, None]),
            ("answers get lost", 3, &[], &|a, b| (a, b) != (MANAGER, 0), [Some(7), None, None, None]),
            ("nothing gets to the node", 3, &[], &|_, b| b != 0, [Some(7), Some(7), Some(39), Some(65)]),
            ("Manager down", 3, &[], &|a, b| a != MANAGER && b != MANAGER, [None; 4]),
            // Its half has no Manager; the other one goes on.
            ("half without the Manager", 4, &[], &|a, b| within(&[0, 1], a, b), [Some(2), Some(2), Some(39), Some(59)]),
            // The Manager is in contact with a minority, so it replaces nothing.
            ("most without the Manager", 5, &[], &|a, b| within(&[0, 1, 2], a, b), [Some(14), Some(14), None, None]),
            (
                "isolated while a new Manager takes over",
                3,
                &[CUT + 30],
                &|a, b| a != 0 && b != 0,
                [Some(2), Some(2), Some(39), Some(89)],
            ),
        ];
        for (name, size, restarts, links, [not_ready, unreachable, fenced, lost]) in cases {
            let got = after_cut(size, restarts, links);
            let want = Seen { not_ready, unreachable, fenced, lost };
            let close = |a: Option<u64>, b: Option<u64>| match (a, b) {
                (Some(a), Some(b)) => a.abs_diff(b) <= 3,
                (a, b) => a == b,
            };
            let same = close(got.not_ready, want.not_ready)
                && close(got.unreachable, want.unreachable)
                && close(got.fenced, want.fenced)
                && close(got.lost, want.lost);
            assert!(same, "{name}: {got:?}, not {want:?}");
        }
    }

    /// Whatever the network and the Managers do, nothing is replaced that runs.
    #[test]
    fn never_two_copies() {
        let mut lost = 0;
        for seed in 0..300 {
            let mut random = StdRng::seed_from_u64(seed);
            let size = random.random_range(1..=6);
            // Phases of some length, each with its own broken links.
            let broken = random.random_range(0.0..0.9);
            let mut phases = Vec::new();
            let mut end = 0;
            while end < 800 {
                end += *[2, 5, 17, 45, 70, 150].get(random.random_range(0..6)).unwrap();
                let all: Vec<_> = (0..size).chain([MANAGER]).collect();
                let pairs = all.iter().flat_map(|a| all.iter().map(move |b| (*a, *b)));
                let cut: HashSet<_> = pairs.filter(|_| random.random_bool(broken)).collect();
                phases.push((end, cut));
            }
            let links = |second, a, b| !phases.iter().find(|(end, _)| second < *end).unwrap().1.contains(&(a, b));
            let restarts: Vec<_> = (0..random.random_range(0..4)).map(|_| random.random_range(0..800)).collect();
            let mut cluster = Cluster::new(size, &links, &restarts);
            for step in 0..1600 {
                cluster.step(step);
                lost += cluster.states.iter().filter(|s| s.state == NodeState::Lost).count();
            }
        }
        assert!(lost > 1000, "hardly anything happened: {lost}");
    }

    #[test]
    fn nodes_that_joined_since_do_not_vote() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        // `old` nodes know each other; the Manager reaches `reached` of them and
        // the `new` ones.
        for (old, reached, new, want) in [
            (3, 1, 0, NodeState::NotReady),
            (3, 1, 3, NodeState::NotReady),
            (3, 2, 3, NodeState::Lost),
            (4, 2, 0, NodeState::Lost),
        ] {
            let mut liveness = Liveness::new(start);
            let names: Vec<_> = (0..old + new).map(name).collect();
            let mut state = NodeState::Ready;
            for secs in 1..200 {
                for i in (old - reached)..(old + new) {
                    liveness.ping(&names[i], Some(at(secs - 1)), &[], at(secs));
                }
                let members = names.iter().enumerate().map(|(i, name)| Member {
                    name,
                    state: NodeState::Ready,
                    age: Duration::from_secs(if i < old { 1000 } else { 0 } + secs),
                    reported: Duration::from_secs(20 + secs),
                    lease: LEASE,
                });
                state = liveness.check(members.collect(), at(secs)).iter().find(|(n, _)| *n == "n0").unwrap().1.state;
            }
            assert_eq!(state, want, "{old} {reached} {new}");
        }
    }
}
