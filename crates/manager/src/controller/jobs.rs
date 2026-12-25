use std::time::SystemTime;

use atellar_api::timestamp;
use atellar_api::v1::{self, ContainerPhase, JobPhase};

use super::{Changes, finished, from_template, owner};

const DEFAULT_BACKOFF_LIMIT: i32 = 6;

/// Runs containers until `completions` succeeded, at most `parallelism` at a
/// time; more than `backoff_limit` failures fail the Job. Containers never
/// restart in place, so every failure is one counted attempt. A finished Job
/// never starts again, whatever happened to its containers.
pub fn job<'a>(j: &v1::Job, owned: &[&'a v1::Container], now: SystemTime) -> (Changes<'a>, v1::JobStatus) {
    let active: Vec<_> = owned.iter().copied().filter(|c| !finished(c)).collect();
    if over(j) {
        let status = v1::JobStatus { active: active.len() as i32, ..v1::JobStatus::clone(&j.status) };
        return (Changes { delete: active, ..Default::default() }, status);
    }
    let count = |phase: ContainerPhase| owned.iter().filter(|c| c.status.phase == phase).count() as i32;
    let mut status = v1::JobStatus {
        phase: JobPhase::Running.into(),
        active: active.len() as i32,
        succeeded: count(ContainerPhase::Succeeded),
        failed: count(ContainerPhase::Failed),
        start_time: j.status.start_time.as_option().cloned().unwrap_or_else(|| timestamp(now)).into(),
        ..Default::default()
    };

    let spec = &j.spec;
    let completions = spec.completions.max(1);
    let backoff_limit = if spec.backoff_limit == 0 { DEFAULT_BACKOFF_LIMIT } else { spec.backoff_limit };
    if status.succeeded >= completions || status.failed > backoff_limit {
        let succeeded = status.succeeded >= completions;
        status.phase = if succeeded { JobPhase::Succeeded } else { JobPhase::Failed }.into();
        status.completion_time = timestamp(now).into();
        return (Changes { delete: active, ..Default::default() }, status);
    }
    let missing = (spec.parallelism.max(1) - status.active).min(completions - status.succeeded - status.active);
    let create = std::iter::repeat_n(run(j), missing.max(0) as usize).collect();
    (Changes { create, ..Default::default() }, status)
}

/// One container of a Job.
pub(super) fn run(j: &v1::Job) -> v1::Container {
    let spec = &j.spec;
    let mut container = from_template(&j.meta.namespace, owner("job", &j.meta.name), &spec.template, &spec.placement);
    container.spec.get_or_insert_default().restart_policy = v1::RestartPolicy::No.into();
    container
}

/// Whether a Job succeeded or failed.
pub(super) fn over(j: &v1::Job) -> bool {
    j.status.phase == JobPhase::Succeeded || j.status.phase == JobPhase::Failed
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::super::testing::container;
    use super::*;

    const FAILED: ContainerPhase = ContainerPhase::Failed;
    const RUNNING: ContainerPhase = ContainerPhase::Running;
    const SUCCEEDED: ContainerPhase = ContainerPhase::Succeeded;

    #[test]
    fn runs_to_completion() {
        let now = UNIX_EPOCH + Duration::from_secs(1000);
        let template = v1::Template { spec: v1::ContainerSpec::default().into(), ..Default::default() };
        let spec = v1::JobSpec {
            completions: 3,
            parallelism: 2,
            backoff_limit: 1,
            template: template.into(),
            ..Default::default()
        };
        let new = v1::Job {
            meta: v1::Meta { name: "j".into(), ..Default::default() }.into(),
            spec: spec.into(),
            ..Default::default()
        };
        let done = v1::JobStatus {
            phase: JobPhase::Succeeded.into(),
            succeeded: 3,
            start_time: timestamp(UNIX_EPOCH).into(),
            completion_time: timestamp(UNIX_EPOCH).into(),
            ..Default::default()
        };
        let over = v1::Job { status: done.clone().into(), ..new.clone() };
        for (name, j, owned, create, delete, phase) in [
            ("starts parallelism", &new, &[][..], 2, 0, JobPhase::Running),
            ("tops up", &new, &[SUCCEEDED, RUNNING], 1, 0, JobPhase::Running),
            ("last completion", &new, &[SUCCEEDED, SUCCEEDED, RUNNING], 0, 0, JobPhase::Running),
            ("succeeds", &new, &[SUCCEEDED, SUCCEEDED, SUCCEEDED], 0, 0, JobPhase::Succeeded),
            ("fails past backoff and stops active", &new, &[FAILED, FAILED, RUNNING], 0, 1, JobPhase::Failed),
            ("stays finished without its containers", &over, &[], 0, 0, JobPhase::Succeeded),
            ("stops what is left of a finished one", &over, &[RUNNING], 0, 1, JobPhase::Succeeded),
        ] {
            let owned: Vec<_> = owned.iter().map(|phase| container("c", "", false, *phase)).collect();
            let (changes, status) = job(j, &owned.iter().collect::<Vec<_>>(), now);
            let got = (changes.create.len(), changes.delete.len(), status.phase.as_known());
            assert_eq!(got, (create, delete, Some(phase)), "{name}");
            for c in &changes.create {
                assert_eq!(
                    (c.owner.as_str(), c.spec.restart_policy),
                    ("job/j", v1::RestartPolicy::No.into()),
                    "{name}"
                );
            }
            assert_eq!(status.completion_time.is_set(), phase != JobPhase::Running, "{name}");
            if j.status.is_set() {
                assert_eq!(v1::JobStatus { active: 0, ..status }, done, "{name}");
            }
        }
    }
}
