//! What happens to a container whose task ended (pure).

use std::time::Duration;

use atellar_api::v1::{ContainerPhase, RestartPolicy};

const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(5 * 60);
/// The backoff starts over once a task ran for this long.
const RESET_AFTER: Duration = Duration::from_secs(10 * 60);

/// The phase a container ends in, unless its policy restarts it.
pub fn finished(policy: RestartPolicy, code: i32) -> Option<ContainerPhase> {
    match (policy, code) {
        (RestartPolicy::No | RestartPolicy::OnFailure, 0) => Some(ContainerPhase::Succeeded),
        (RestartPolicy::No, _) => Some(ContainerPhase::Failed),
        _ => None,
    }
}

/// The delays between the restarts of a container: none after the first crash,
/// then they double.
#[derive(Default)]
pub struct Backoff(Duration);

impl Backoff {
    /// The delay before the next start, after a task that ran for `ran` (zero
    /// when it did not start).
    pub fn after(&mut self, ran: Duration) -> Duration {
        if ran > RESET_AFTER {
            self.0 = Duration::ZERO;
        }
        let delay = self.0;
        self.0 = (2 * delay).clamp(MIN_BACKOFF, MAX_BACKOFF);
        delay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policies() {
        use ContainerPhase as Phase;
        for (policy, code, want) in [
            (RestartPolicy::No, 0, Some(Phase::Succeeded)),
            (RestartPolicy::No, 3, Some(Phase::Failed)),
            (RestartPolicy::OnFailure, 0, Some(Phase::Succeeded)),
            (RestartPolicy::OnFailure, 1, None),
            (RestartPolicy::Always, 0, None),
            (RestartPolicy::Unspecified, 0, None),
            (RestartPolicy::Unspecified, 1, None),
        ] {
            assert_eq!(finished(policy, code), want, "{policy:?} {code}");
        }
    }

    #[test]
    fn backoff_doubles_and_resets() {
        let mut backoff = Backoff::default();
        for (ran, want) in [(9, 0), (0, 1), (5, 2), (600, 4), (0, 8), (601, 0), (0, 1)] {
            assert_eq!(backoff.after(Duration::from_secs(ran)).as_secs(), want, "ran {ran}");
        }
        for _ in 0..10 {
            backoff.after(Duration::ZERO);
        }
        assert_eq!(backoff.after(Duration::ZERO), MAX_BACKOFF);
    }
}
