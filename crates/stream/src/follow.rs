use std::time::Duration;

use connectrpc::ConnectError;
use http::{HeaderName, HeaderValue};
use tokio::time::{Instant, sleep};

/// Carries the leader's address on errors from a Manager standby, so clients
/// connect there next.
const LEADER_HEADER: HeaderName = HeaderName::from_static("atellar-leader");

const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// The error a Manager standby answers every call with. `leader` is empty
/// while no replica leads.
pub fn not_leader(leader: &str) -> ConnectError {
    let mut err = ConnectError::unavailable(format!("not the leader; connect to {leader}"));
    if let Ok(value) = HeaderValue::try_from(leader) {
        // Unary calls answer with headers, streams with trailers.
        err.response_headers_mut().insert(LEADER_HEADER, value.clone());
        err.trailers_mut().insert(LEADER_HEADER, value);
    }
    err
}

/// The address a standby named in `err`.
pub fn leader(err: &ConnectError) -> Option<&str> {
    let value = err.response_headers().get(LEADER_HEADER).or_else(|| err.trailers().get(LEADER_HEADER))?;
    value.to_str().ok().filter(|leader| !leader.is_empty())
}

/// Keeps a stream to one of `addrs` open until dropped: `run` holds the
/// stream to the given address and returns when it breaks. A standby's leader
/// address is tried next at once; any other failure moves to the next address
/// after a backoff that grows to 30s and resets once a stream lasted that
/// long.
///
/// # Panics
///
/// When `addrs` is empty.
pub async fn follow<Fut>(mut addrs: Vec<String>, mut run: impl FnMut(String) -> Fut) -> !
where
    Fut: Future<Output = anyhow::Result<()>>,
{
    let mut backoff = MIN_BACKOFF;
    let mut redirected = false;
    let mut i = 0;
    loop {
        let addr = addrs[i].clone();
        let start = Instant::now();
        let result = run(addr.clone()).await;
        let leader = result.as_ref().err().and_then(|e| e.downcast_ref()).and_then(leader).filter(|l| *l != addr);
        i = match leader {
            Some(leader) => addrs.iter().position(|a| a == leader).unwrap_or_else(|| {
                addrs.push(leader.to_owned());
                addrs.len() - 1
            }),
            None => (i + 1) % addrs.len(),
        };
        // During a failover two standbys may name each other, so only the
        // first redirect in a row is free.
        if leader.is_some() && !redirected {
            redirected = true;
            continue;
        }
        redirected = false;
        match result {
            Ok(()) => tracing::warn!(addr, "stream ended"),
            Err(e) => tracing::warn!(addr, "stream ended: {e:#}"),
        }
        if start.elapsed() > MAX_BACKOFF {
            backoff = MIN_BACKOFF;
        }
        sleep(backoff).await;
        backoff = (2 * backoff).min(MAX_BACKOFF);
    }
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, anyhow};
    use tokio::sync::mpsc;

    use super::*;

    /// The addresses `follow` tries, with the seconds since the start.
    async fn tried(addrs: &[&str], count: usize, answer: impl Fn(&str) -> anyhow::Result<()>) -> Vec<(String, u64)> {
        let start = Instant::now();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let run = |addr: String| {
            let result = answer(&addr);
            tx.send((addr, start.elapsed().as_secs())).unwrap();
            async { result }
        };
        let mut tried = Vec::new();
        tokio::select! {
            biased;
            () = async { while tried.len() < count { tried.push(rx.recv().await.unwrap()) } } => tried,
            _ = follow(addrs.iter().map(|a| a.to_string()).collect(), run) => unreachable!(),
        }
    }

    fn at(want: &[(&str, u64)]) -> Vec<(String, u64)> {
        want.iter().map(|(a, t)| (a.to_string(), *t)).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn goes_to_the_leader_at_once() {
        // A standby names a leader that is not in the list.
        let got = tried(&["a:1", "b:1"], 3, |addr| match addr {
            "a:1" => Err(not_leader("c:1")).context("sync"),
            _ => Ok(()),
        });
        assert_eq!(got.await, at(&[("a:1", 0), ("c:1", 0), ("a:1", 1)]));
    }

    #[tokio::test(start_paused = true)]
    async fn redirects_do_not_spin() {
        let got = tried(&["a:1", "b:1"], 5, |addr| Err(not_leader(if addr == "a:1" { "b:1" } else { "a:1" }).into()));
        assert_eq!(got.await, at(&[("a:1", 0), ("b:1", 0), ("a:1", 1), ("b:1", 1), ("a:1", 3)]));
    }

    #[tokio::test(start_paused = true)]
    async fn backs_off_through_the_addresses() {
        let got = tried(&["a:1", "b:1"], 8, |addr| match addr {
            "a:1" => Err(anyhow!("refused")),
            // Not a redirect: no leader yet.
            _ => Err(not_leader("").into()),
        });
        let want = [0, 1, 3, 7, 15, 31, 61, 91];
        let want: Vec<_> = want.iter().enumerate().map(|(i, t)| (["a:1", "b:1"][i % 2], *t)).collect();
        assert_eq!(got.await, at(&want));
    }

    #[test]
    fn leader_of_an_error() {
        assert_eq!(leader(&not_leader("m:1")), Some("m:1"));
        assert_eq!(leader(&not_leader("")), None);
        assert_eq!(leader(&ConnectError::unavailable("plain")), None);
    }
}
