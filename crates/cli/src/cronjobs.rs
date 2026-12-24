use anyhow::Result;
use atellar_api::v1;
use clap::{Args, Subcommand};

use crate::Env;
use crate::jobs::JobSpec;
use crate::kinds::{self, Namespace, kind};
use crate::print::{age, utc, yes_no};
use crate::spec::parse_enum;

kind!(CronJob: namespaced "cronjobs", Verb, cron_jobs {
    list_cron_jobs, watch_cron_jobs, get get_cron_job, update update_cron_job, delete delete_cron_job
}, |c| {
    "NAMESPACE": c.meta.namespace,
    "NAME": c.meta.name,
    "SCHEDULE": c.schedule,
    "SUSPENDED": yes_no(c.suspend),
    "ACTIVE": c.status.active_jobs.len(),
    "LAST": c.status.last_schedule_time.as_option().map(|t| utc(t, "%Y-%m-%d %H:%M")).unwrap_or_default(),
    "AGE": age(&c.meta),
});

#[derive(Subcommand)]
pub enum Verb {
    /// Create jobs on a cron schedule
    Create {
        name: String,
        #[command(flatten)]
        ns: Namespace,
        #[command(flatten)]
        spec: Box<JobSpec>,
        /// cron schedule, e.g. "*/5 * * * *"
        #[arg(long)]
        schedule: String,
        /// allow, forbid or replace overlapping runs
        #[arg(long, default_value = "allow", value_parser = parse_enum::<v1::ConcurrencyPolicy>)]
        concurrency: v1::ConcurrencyPolicy,
    },
    /// Stop creating jobs
    Suspend(Suspend),
    /// Create jobs on schedule again
    Resume(Suspend),
}

#[derive(Args)]
pub struct Suspend {
    name: String,
    #[command(flatten)]
    ns: Namespace,
}

impl Suspend {
    async fn run(self, env: &mut Env<'_>, suspend: bool) -> Result<()> {
        env.update(&self.ns.namespace, &self.name, |c: &mut v1::CronJob| {
            c.suspend = suspend;
            Ok(())
        })
        .await
    }
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        match self {
            Verb::Create { name, ns, spec, schedule, concurrency } => {
                let cron_job = v1::CronJob {
                    meta: ns.meta(name).into(),
                    schedule,
                    concurrency_policy: concurrency.into(),
                    job: spec.message()?.into(),
                    ..Default::default()
                };
                let req = v1::CreateCronJobRequest { cron_job: cron_job.into(), ..Default::default() };
                let created = env.hub().await?.cron_jobs.create_cron_job(req).await?;
                env.print(&[created.into_owned()])
            }
            Verb::Suspend(s) => s.run(env, true).await,
            Verb::Resume(s) => s.run(env, false).await,
        }
    }
}
