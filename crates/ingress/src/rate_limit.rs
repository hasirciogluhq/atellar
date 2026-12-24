//! Limits the requests of each client address.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use atellar_api::v1;
use tokio::time::Instant;

/// A token bucket for each client address. Only the time a bucket is full again
/// is stored; a client without an entry has a full one.
#[derive(Debug)]
pub struct RateLimiter {
    requests: u32,
    window: Duration,
    full: Mutex<HashMap<IpAddr, Instant>>,
}

impl RateLimiter {
    pub fn new(limit: &v1::RateLimit) -> Self {
        let (requests, window) = parts(limit);
        Self { requests, window, full: Mutex::default() }
    }

    /// Whether this enforces `limit`.
    pub fn is(&self, limit: &v1::RateLimit) -> bool {
        (self.requests, self.window) == parts(limit)
    }

    /// Takes a request from the client's bucket, or returns when there is one
    /// again.
    pub fn take(&self, client: IpAddr) -> Result<(), Duration> {
        let now = Instant::now();
        let mut buckets = self.full.lock().unwrap_or_else(PoisonError::into_inner);
        let full = buckets.entry(bucket(client)).or_insert(now);
        let next = (*full).max(now) + self.window / self.requests;
        match (next - now).checked_sub(self.window) {
            Some(wait) if !wait.is_zero() => Err(wait),
            _ => {
                *full = next;
                Ok(())
            }
        }
    }

    /// Forgets full buckets.
    pub fn sweep(&self) {
        let now = Instant::now();
        self.full.lock().unwrap_or_else(PoisonError::into_inner).retain(|_, full| *full > now);
    }
}

fn parts(limit: &v1::RateLimit) -> (u32, Duration) {
    (limit.requests.max(1) as u32, Duration::from_secs(limit.seconds.max(1) as u64))
}

/// One IPv6 client usually has a whole /64.
fn bucket(client: IpAddr) -> IpAddr {
    match client {
        IpAddr::V4(_) => client,
        IpAddr::V6(ip) => Ipv6Addr::from_bits(ip.to_bits() & !u128::from(u64::MAX)).into(),
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::advance;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn limits_each_client() {
        let limiter = RateLimiter::new(&v1::RateLimit { requests: 3, seconds: 6, ..Default::default() });
        let start = Instant::now();
        for (at, client, want) in [
            (0, "192.0.2.1", Ok(())),
            (0, "192.0.2.1", Ok(())),
            (0, "192.0.2.1", Ok(())),
            (0, "192.0.2.1", Err(2)),
            (0, "192.0.2.2", Ok(())),
            (1, "192.0.2.1", Err(1)),
            (2, "192.0.2.1", Ok(())),
            (2, "192.0.2.1", Err(2)),
            // Full again, not more.
            (60, "192.0.2.1", Ok(())),
            (60, "192.0.2.1", Ok(())),
            (60, "192.0.2.1", Ok(())),
            (60, "192.0.2.1", Err(2)),
            (60, "2001:db8::1", Ok(())),
            (60, "2001:db8::2", Ok(())),
            (60, "2001:db8::ffff:0:0:3", Ok(())),
            (60, "2001:db8::4", Err(2)),
            (60, "2001:db8:0:1::1", Ok(())),
        ] {
            advance(start + Duration::from_secs(at) - Instant::now()).await;
            let got = limiter.take(client.parse().unwrap());
            assert_eq!(got, want.map_err(Duration::from_secs), "{client} at {at}s");
        }
        limiter.sweep();
        assert_eq!(limiter.full.lock().unwrap().len(), 3);
        advance(Duration::from_secs(6)).await;
        limiter.sweep();
        assert!(limiter.full.lock().unwrap().is_empty());
    }
}
