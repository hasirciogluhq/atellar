//! What nodes tell each other about their contact with the Manager.
//!
//! A node that lost its Manager asks its peers: `ATLL`, 8 random bytes and
//! whether to speak for it. The answer repeats the first 12 bytes and adds two
//! ages in milliseconds: of the peer's own contact with the Manager, and of the
//! last contact in which it spoke for the asking node.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const MAGIC: [u8; 4] = *b"ATLL";
const HEAD: usize = MAGIC.len() + 8;
pub const REQUEST: usize = HEAD + 1;
pub const ANSWER: usize = HEAD + 8;
const NEVER: u32 = u32::MAX;
/// A peer whose last answer is older speaks for the node only after the next
/// one: it must not vouch for a node that hears nothing.
const ANSWERED_WITHIN: Duration = Duration::from_secs(3);

/// What a node tells its peers.
#[derive(Clone, Debug)]
pub struct Standing {
    /// Its last contact with the Manager; its start before the first one.
    pub manager: Instant,
    /// By peer: its last contact with the Manager in which it spoke for the peer.
    pub spoke_for: HashMap<String, Instant>,
}

/// The answer of a peer, whose ages count from some moment after `asked`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Answer {
    pub asked: Instant,
    pub manager: Duration,
    pub spoke_for_us: Option<Duration>,
}

/// Asks and answers; the packets are the caller's to send.
pub struct Standings(Mutex<State>);

struct State {
    own: Standing,
    peers: HashMap<Ipv4Addr, String>,
    pending: HashMap<Ipv4Addr, (u64, Instant)>,
    answers: HashMap<String, Answer>,
    /// The peers that asked to be spoken for.
    askers: HashMap<String, Instant>,
}

impl Default for Standings {
    fn default() -> Self {
        let own = Standing { manager: Instant::now(), spoke_for: HashMap::new() };
        let state = State {
            own,
            peers: HashMap::new(),
            pending: HashMap::new(),
            answers: HashMap::new(),
            askers: HashMap::new(),
        };
        Self(state.into())
    }
}

impl Standings {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_peers(&self, peers: HashMap<Ipv4Addr, String>) {
        let mut state = self.state();
        state.answers.retain(|node, _| peers.values().any(|n| n == node));
        state.peers = peers;
    }

    pub fn set_own(&self, own: Standing) {
        self.state().own = own;
    }

    /// The packets that ask every peer.
    pub fn ask(&self, fenced: bool, now: Instant) -> Vec<(Ipv4Addr, [u8; REQUEST])> {
        let State { peers, pending, answers, .. } = &mut *self.state();
        *pending = peers.keys().map(|&ip| (ip, (rand::random(), now))).collect();
        let packet = |(&ip, node): (&Ipv4Addr, &String)| {
            let answered = answers.get(node).is_some_and(|a| now - a.asked <= ANSWERED_WITHIN);
            let mut packet = [0; REQUEST];
            packet[..MAGIC.len()].copy_from_slice(&MAGIC);
            packet[MAGIC.len()..HEAD].copy_from_slice(&pending[&ip].0.to_be_bytes());
            packet[HEAD] = (answered && !fenced).into();
            (ip, packet)
        };
        peers.iter().map(packet).collect()
    }

    /// The answer to a request of a peer; anything else gets none.
    pub fn answer(&self, packet: &[u8], from: Ipv4Addr, now: Instant) -> Option<[u8; ANSWER]> {
        content(packet).filter(|_| packet.len() == REQUEST)?;
        let mut state = self.state();
        let node = state.peers.get(&from)?.clone();
        let mut answer = [0; ANSWER];
        answer[..HEAD].copy_from_slice(&packet[..HEAD]);
        let ages = [Some(&state.own.manager), state.own.spoke_for.get(&node)];
        for (age, bytes) in ages.into_iter().zip(answer[HEAD..].as_chunks_mut::<4>().0) {
            let age = age.map(|at| now.saturating_duration_since(*at).as_millis());
            let age = age.map_or(NEVER, |ms| ms.min(u128::from(NEVER - 1)) as u32);
            *bytes = age.to_be_bytes();
        }
        if packet[HEAD] == 1 {
            state.askers.insert(node, now);
        }
        Some(answer)
    }

    /// Takes the answer to the last request to a peer.
    pub fn receive(&self, packet: &[u8], from: Ipv4Addr) {
        let Some(content) = content(packet).filter(|_| packet.len() == ANSWER) else { return };
        let State { peers, pending, answers, .. } = &mut *self.state();
        let Some((_, asked)) = pending.get(&from).copied().filter(|(c, _)| *c == content) else { return };
        let Some(node) = peers.get(&from) else { return };
        let age = |at: usize| u32::from_be_bytes(packet[at..at + 4].try_into().expect("4 bytes"));
        let manager = Duration::from_millis(age(HEAD).into());
        let spoke_for_us = Some(age(HEAD + 4)).filter(|a| *a != NEVER).map(|a| Duration::from_millis(a.into()));
        answers.insert(node.clone(), Answer { asked, manager, spoke_for_us });
    }

    /// The last answer of every peer.
    pub fn answers(&self) -> HashMap<String, Answer> {
        self.state().answers.clone()
    }

    /// The peers that asked since `since` to be spoken for.
    pub fn askers(&self, since: Instant) -> Vec<String> {
        let mut state = self.state();
        state.askers.retain(|_, at| *at >= since);
        state.askers.keys().cloned().collect()
    }
}

fn content(packet: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(packet.strip_prefix(&MAGIC)?.first_chunk().copied()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_and_answers() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let (a, b) = (Ipv4Addr::new(100, 64, 0, 1), Ipv4Addr::new(100, 64, 0, 2));
        let (asker, peer) = (Standings::default(), Standings::default());
        asker.set_peers([(b, "b".to_owned())].into());
        peer.set_peers([(a, "a".to_owned())].into());

        // It did not speak for the asker yet.
        peer.set_own(Standing { manager: at(0), spoke_for: HashMap::new() });
        let old = asker.ask(false, at(1))[0].1;
        let request = asker.ask(false, at(2))[0].1;
        let answer = peer.answer(&request, a, at(3)).unwrap();
        let (three, two) = (Duration::from_secs(3), Duration::from_secs(2));
        asker.receive(&peer.answer(&old, a, at(3)).unwrap(), b);
        asker.receive(&answer, a);
        assert!(asker.answers().is_empty(), "an old answer or one of another node");
        asker.receive(&answer, b);
        let want = Answer { asked: at(2), manager: three, spoke_for_us: None };
        assert_eq!(asker.answers(), [("b".to_owned(), want)].into());
        // It asks to be spoken for once it hears the peer.
        assert_eq!(peer.askers(at(3)), [""; 0]);
        peer.answer(&asker.ask(false, at(3))[0].1, a, at(3)).unwrap();
        assert_eq!((peer.askers(at(3)), peer.askers(at(4))), (vec!["a".to_owned()], vec![]));

        // Fenced, it gets answers but nobody speaks for it.
        peer.set_own(Standing { manager: at(5), spoke_for: [("a".to_owned(), at(6))].into() });
        let request = asker.ask(true, at(7))[0].1;
        asker.receive(&peer.answer(&request, a, at(8)).unwrap(), b);
        let want = Answer { asked: at(7), manager: three, spoke_for_us: Some(two) };
        assert_eq!((asker.answers()["b"], peer.askers(at(0)).len()), (want, 0));

        for (packet, from) in [(&request[..], b), (&request[1..], a), (&request[..HEAD], a), (&[0; REQUEST], a)] {
            assert_eq!(peer.answer(packet, from, at(8)), None, "{packet:?}");
        }
        asker.set_peers(HashMap::new());
        assert!(asker.answers().is_empty() && asker.ask(false, at(9)).is_empty());
    }
}
