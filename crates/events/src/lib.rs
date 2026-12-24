//! In-process event bus. Every state change is published here and fanned out
//! to open watches and sync streams. [`Queue`] turns events into work.

mod queue;

use std::sync::Mutex;

use tokio::sync::mpsc;

pub use queue::Queue;

/// Per-subscriber queue length. A subscriber that falls this far behind is
/// dropped; its client reconnects and gets a fresh snapshot.
const BUFFER: usize = 1024;

type Filter<T> = Box<dyn Fn(&T) -> bool + Send>;

struct Subscriber<T> {
    filter: Option<Filter<T>>,
    tx: mpsc::Sender<T>,
}

/// Fans out values to subscribers.
pub struct Broker<T> {
    subs: Mutex<Vec<Subscriber<T>>>,
}

/// Receives the values accepted by its filter. `recv` returns `None` once the
/// subscriber was dropped for being slow or the broker closed it. Dropping the
/// subscription cancels it.
pub type Subscription<T> = mpsc::Receiver<T>;

impl<T> Default for Broker<T> {
    fn default() -> Self {
        Self { subs: Mutex::new(Vec::new()) }
    }
}

impl<T: Clone> Broker<T> {
    pub fn subscribe(&self) -> Subscription<T> {
        self.add(None)
    }

    pub fn subscribe_filtered(&self, filter: impl Fn(&T) -> bool + Send + 'static) -> Subscription<T> {
        self.add(Some(Box::new(filter)))
    }

    fn add(&self, filter: Option<Filter<T>>) -> Subscription<T> {
        let (tx, rx) = mpsc::channel(BUFFER);
        self.subs.lock().unwrap().push(Subscriber { filter, tx });
        rx
    }

    /// Never blocks: subscribers whose queue is full are dropped.
    pub fn publish(&self, v: T) {
        self.subs.lock().unwrap().retain(|s| {
            if s.filter.as_ref().is_some_and(|f| !f(&v)) {
                return !s.tx.is_closed();
            }
            s.tx.try_send(v.clone()).is_ok()
        });
    }

    /// Drops every current subscriber, e.g. when the source lost events and
    /// subscribers must resync from a fresh snapshot.
    pub fn close_all(&self) {
        self.subs.lock().unwrap().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn filters_and_fans_out() {
        let b = Broker::default();
        let mut all = b.subscribe();
        let mut even = b.subscribe_filtered(|v: &i32| v % 2 == 0);
        for v in 1..=4 {
            b.publish(v);
        }
        b.close_all();
        for want in [Some(1), Some(2), Some(3), Some(4), None] {
            assert_eq!(all.recv().await, want);
        }
        for want in [Some(2), Some(4), None] {
            assert_eq!(even.recv().await, want);
        }
    }

    #[tokio::test]
    async fn drops_slow_subscribers_only() {
        let b = Broker::default();
        let mut slow = b.subscribe();
        for v in 0..BUFFER {
            b.publish(v);
        }
        let mut fast = b.subscribe();
        b.publish(BUFFER);
        assert_eq!(fast.recv().await, Some(BUFFER));
        for v in 0..BUFFER {
            assert_eq!(slow.recv().await, Some(v));
        }
        assert_eq!(slow.recv().await, None);
    }

    #[test]
    fn forgets_cancelled_subscribers() {
        let b = Broker::default();
        drop(b.subscribe_filtered(|_: &i32| false));
        b.publish(1);
        assert!(b.subs.lock().unwrap().is_empty());
    }
}
