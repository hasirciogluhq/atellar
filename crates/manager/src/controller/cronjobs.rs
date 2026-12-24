use std::cmp::Reverse;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use atellar_api::v1::{self, ConcurrencyPolicy, JobPhase};
use atellar_api::{system_time, timestamp};
use atellar_cron::Schedule;

use super::jobs::over;
use super::owner;

/// How many finished Jobs of a CronJob stay for inspection.
const KEEP_FINISHED: usize = 3;

/// What a CronJob wants changed.
#[derive(Debug, Default)]
pub struct Runs {
    pub create: Option<v1::Job>,
    /// Replaced Jobs with their final status.
    pub stop: Vec<v1::Job>,
    /// The names of old finished Jobs.
    pub prune: Vec<String>,
    pub status: v1::CronJobStatus,
}

/// Starts a Job at each schedule time. Missed runs collapse into one run for
/// the latest missed time. Job names derive from the schedule time, so a
/// repeated pass never starts the same run twice.
pub fn cron_job(cj: &v1::CronJob, jobs: &[&v1::Job], now: SystemTime) -> anyhow::Result<Runs> {
    let schedule: Schedule = cj.schedule.parse()?;
    let last = cj.status.last_schedule_time.as_option().unwrap_or(&cj.meta.create_time);
    let mut runs = Runs {
        status: v1::CronJobStatus { last_schedule_time: cj.status.last_schedule_time.clone(), ..Default::default() },
        ..Default::default()
    };
    let (mut finished, mut active): (Vec<&v1::Job>, Vec<&v1::Job>) = jobs.iter().partition(|j| over(j));
    if !cj.suspend
        && let Some(due) = latest(&schedule, system_time(last), now)
    {
        runs.status.last_schedule_time = timestamp(due).into();
        let minute = due.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() / 60;
        let name = format!("{}-{minute}", cj.meta.name);
        // The Hub may not have confirmed the schedule time of a run already
        // started.
        let started = jobs.iter().any(|j| j.meta.name == name);
        let forbidden = cj.concurrency_policy == ConcurrencyPolicy::Forbid && !active.is_empty();
        if !started && !forbidden {
            runs.create = Some(v1::Job {
                meta: v1::Meta { name, namespace: cj.meta.namespace.clone(), ..Default::default() }.into(),
                spec: cj.job.clone(),
                owner: owner("cronjob", &cj.meta.name),
                ..Default::default()
            });
        }
    }
    active.extend(&runs.create);
    if cj.concurrency_policy == ConcurrencyPolicy::Replace
        && let Some(newest) = active.iter().map(|j| run_time(j)).max()
    {
        let (current, replaced) = active.into_iter().partition(|j| run_time(j) == newest);
        active = current;
        runs.stop = replaced.into_iter().map(|j| stopped(j, newest)).collect();
    }
    runs.status.active_jobs = active.iter().map(|j| j.meta.name.clone()).collect();
    runs.status.active_jobs.sort_unstable();
    finished.sort_by_key(|j| Reverse(run_time(j)));
    runs.prune = finished.iter().skip(KEEP_FINISHED).map(|j| j.meta.name.clone()).collect();
    Ok(runs)
}

/// The schedule time a Job's name ends with.
fn run_time(j: &v1::Job) -> SystemTime {
    let minutes: u32 = j.meta.name.rsplit_once('-').and_then(|(_, n)| n.parse().ok()).unwrap_or_default();
    UNIX_EPOCH + Duration::from_secs(60 * u64::from(minutes))
}

/// `j` replaced by a run started at `at`.
fn stopped(j: &v1::Job, at: SystemTime) -> v1::Job {
    let mut j = j.clone();
    let status = j.status.get_or_insert_default();
    status.phase = JobPhase::Failed.into();
    status.completion_time = timestamp(at).into();
    j
}

/// The last schedule time in `(last, now]`.
fn latest(schedule: &Schedule, last: SystemTime, now: SystemTime) -> Option<SystemTime> {
    std::iter::successors(schedule.next(last), |t| schedule.next(*t)).take_while(|t| *t <= now).last()
}

#[cfg(test)]
mod tests {
    use super::*;
    const RUNNING: JobPhase = JobPhase::Running;
    const SUCCEEDED: JobPhase = JobPhase::Succeeded;

    const ALLOW: ConcurrencyPolicy = ConcurrencyPolicy::Allow;
    const FORBID: ConcurrencyPolicy = ConcurrencyPolicy::Forbid;
    const REPLACE: ConcurrencyPolicy = ConcurrencyPolicy::Replace;

    #[test]
    fn schedules() {
        let created = UNIX_EPOCH + Duration::from_secs(1_767_225_600); // 2026-01-01
        let at = |minutes: u64| created + Duration::from_secs(60 * minutes);
        let run = |minutes: u64| format!("c-{}", at(minutes).duration_since(UNIX_EPOCH).unwrap().as_secs() / 60);
        let cron = |policy: ConcurrencyPolicy, last: Option<u64>| v1::CronJob {
            meta: v1::Meta { name: "c".into(), create_time: timestamp(created).into(), ..Default::default() }.into(),
            schedule: "*/10 * * * *".into(),
            concurrency_policy: policy.into(),
            status: last
                .map(|m| v1::CronJobStatus { last_schedule_time: timestamp(at(m)).into(), ..Default::default() })
                .into(),
            ..Default::default()
        };
        let job = |name: String, phase: JobPhase| v1::Job {
            meta: v1::Meta { name, ..Default::default() }.into(),
            status: v1::JobStatus { phase: phase.into(), ..Default::default() }.into(),
            ..Default::default()
        };
        let old = || vec![job("old".into(), RUNNING)];
        let none = Vec::<String>::new;
        for (name, cj, jobs, now, create, stop, prune) in [
            ("not due", cron(ALLOW, None), vec![], at(5), None, none(), none()),
            ("due", cron(ALLOW, None), vec![], at(12), Some(run(10)), none(), none()),
            ("missed runs collapse", cron(ALLOW, None), vec![], at(35), Some(run(30)), none(), none()),
            ("already ran", cron(ALLOW, Some(10)), vec![], at(12), None, none(), none()),
            ("suspended", v1::CronJob { suspend: true, ..cron(ALLOW, None) }, vec![], at(12), None, none(), none()),
            ("allow runs both", cron(ALLOW, None), old(), at(12), Some(run(10)), none(), none()),
            ("forbid skips", cron(FORBID, None), old(), at(12), None, none(), none()),
            ("replace stops active", cron(REPLACE, None), old(), at(12), Some(run(10)), vec!["old".into()], none()),
            (
                "a started run is not replaced by itself",
                cron(REPLACE, None),
                vec![job(run(10), RUNNING)],
                at(12),
                None,
                none(),
                none(),
            ),
            (
                "a replaced run stays stopped until the Hub knows",
                cron(REPLACE, Some(20)),
                vec![job(run(10), RUNNING), job(run(20), RUNNING)],
                at(22),
                None,
                vec![run(10)],
                none(),
            ),
            (
                "prunes finished",
                cron(ALLOW, Some(10)),
                (1..=4).map(|i| job(format!("c-{i}"), SUCCEEDED)).collect(),
                at(12),
                None,
                none(),
                vec!["c-1".into()],
            ),
        ] {
            let runs = cron_job(&cj, &jobs.iter().collect::<Vec<_>>(), now).unwrap();
            let stopped: Vec<_> = runs.stop.iter().map(|j| j.meta.name.clone()).collect();
            assert_eq!(runs.create.as_ref().map(|j| j.meta.name.clone()), create, "{name}");
            assert_eq!((stopped, runs.prune), (stop, prune), "{name}");
            assert!(runs.stop.iter().all(over), "{name}");
            if let Some(j) = &runs.create {
                assert_eq!(j.owner, "cronjob/c", "{name}");
                assert!(runs.status.active_jobs.contains(&j.meta.name), "{name}");
            }
        }
        assert!(cron_job(&v1::CronJob::default(), &[], created).is_err());
    }
}
