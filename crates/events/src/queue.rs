use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::pin::pin;
use std::sync::Mutex;
use std::time::Duration;

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tokio::sync::Notify;
use tokio::time::sleep;

const FIRST_RETRY: Duration = Duration::from_millis(500);
const LAST_RETRY: Duration = Duration::from_secs(60);

/// Keys that need work. A key waits at most once however often it is added,
/// and one that is added while its work runs, runs once more afterwards.
pub struct Queue<K> {
    waiting: Mutex<Waiting<K>>,
    added: Notify,
}

struct Waiting<K> {
    order: VecDeque<K>,
    keys: HashSet<K>,
}

impl<K> Default for Queue<K> {
    fn default() -> Self {
        Self { waiting: Mutex::new(Waiting { order: VecDeque::new(), keys: HashSet::new() }), added: Notify::new() }
    }
}

impl<K: Clone + Eq + Hash> Queue<K> {
    pub fn add(&self, key: K) {
        let mut waiting = self.waiting.lock().unwrap();
        if waiting.keys.insert(key.clone()) {
            waiting.order.push_back(key);
            self.added.notify_one();
        }
    }

    fn next(&self) -> Option<K> {
        let mut waiting = self.waiting.lock().unwrap();
        let key = waiting.order.pop_front()?;
        waiting.keys.remove(&key);
        Some(key)
    }

    /// Runs `work` for the added keys until dropped, for at most `limit` keys
    /// at a time and never twice at once for the same key. Work that returns
    /// false runs again after a pause that doubles with every failure.
    pub async fn run<F: Future<Output = bool>>(&self, limit: usize, work: impl Fn(K) -> F) {
        let mut running = pin!(FuturesUnordered::new());
        let mut busy = HashSet::new();
        // Added again while their work runs.
        let mut again = HashSet::new();
        let mut failures: HashMap<K, u32> = HashMap::new();
        let mut retries = pin!(FuturesUnordered::new());
        let mut retrying = HashSet::new();
        loop {
            while running.len() < limit
                && let Some(key) = self.next()
            {
                if busy.insert(key.clone()) {
                    let done = work(key.clone());
                    running.push(async move { (key, done.await) });
                } else {
                    again.insert(key);
                }
            }
            tokio::select! {
                Some((key, done)) = running.next() => {
                    busy.remove(&key);
                    if again.remove(&key) {
                        self.add(key.clone());
                    }
                    if done {
                        failures.remove(&key);
                    } else {
                        let failed = failures.entry(key.clone()).or_default();
                        let pause = FIRST_RETRY.saturating_mul(1 << (*failed).min(16)).min(LAST_RETRY);
                        *failed += 1;
                        if retrying.insert(key.clone()) {
                            retries.push(async move {
                                sleep(pause).await;
                                key
                            });
                        }
                    }
                }
                Some(key) = retries.next() => {
                    retrying.remove(&key);
                    // Nothing to repeat when an event made it succeed.
                    if failures.contains_key(&key) {
                        self.add(key);
                    }
                }
                () = self.added.notified(), if running.len() < limit => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use tokio::time::{Instant, timeout};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn runs_a_key_once_at_a_time() {
        let queue = Queue::default();
        let (busy, most, runs) = (RefCell::new(HashSet::new()), Cell::new(0), RefCell::new(Vec::new()));
        for key in ["a", "a", "b", "c"] {
            queue.add(key);
        }
        let work = |key| {
            let (queue, busy, most, runs) = (&queue, &busy, &most, &runs);
            async move {
                assert!(busy.borrow_mut().insert(key), "{key} runs twice at once");
                most.set(most.get().max(busy.borrow().len()));
                if key == "a" && runs.borrow().is_empty() {
                    queue.add("a");
                    queue.add("a");
                }
                runs.borrow_mut().push(key);
                sleep(Duration::from_millis(10)).await;
                busy.borrow_mut().remove(key)
            }
        };
        timeout(Duration::from_secs(5), queue.run(2, work)).await.unwrap_err();
        runs.borrow_mut().sort_unstable();
        assert_eq!((runs.take(), most.get()), (vec!["a", "a", "b", "c"], 2));
    }

    #[tokio::test(start_paused = true)]
    async fn retries_with_growing_pauses() {
        let queue = Queue::default();
        queue.add(());
        let (start, runs) = (Instant::now(), RefCell::new(Vec::new()));
        let work = |()| {
            runs.borrow_mut().push(start.elapsed().as_millis());
            std::future::ready(runs.borrow().len() == 4)
        };
        timeout(Duration::from_secs(600), queue.run(1, work)).await.unwrap_err();
        assert_eq!(runs.take(), [0, 500, 1500, 3500]);
    }
}
