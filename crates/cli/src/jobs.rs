use anyhow::Result;
use atellar_api::v1;
use clap::{Args, Subcommand};

use crate::Env;
use crate::kinds::{self, Namespace, kind};
use crate::print::{age, enum_name};
use crate::spec::Spec;

kind!(Job: namespaced "jobs", Verb, jobs {
    list_jobs, watch_jobs, get get_job, delete delete_job
}, |j| {
    "NAMESPACE": j.meta.namespace,
    "NAME": j.meta.name,
    "PHASE": enum_name(j.status.phase),
    "SUCCEEDED": format!("{}/{}", j.status.succeeded, j.spec.completions.max(1)),
    "ACTIVE": j.status.active,
    "FAILED": j.status.failed,
    "CLUSTER": j.status.cluster,
    "AGE": age(&j.meta),
});

#[derive(Subcommand)]
pub enum Verb {
    /// Run containers to completion
    Create {
        name: String,
        #[command(flatten)]
        ns: Namespace,
        #[command(flatten)]
        spec: Box<JobSpec>,
    },
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let Verb::Create { name, ns, spec } = self;
        let job = v1::Job { meta: ns.meta(name).into(), spec: spec.message()?.into(), ..Default::default() };
        let req = v1::CreateJobRequest { job: job.into(), ..Default::default() };
        let created = env.hub().await?.jobs.create_job(req).await?;
        env.print(&[created.into_owned()])
    }
}

/// Shared by jobs and cronjobs.
#[derive(Args)]
pub struct JobSpec {
    #[command(flatten)]
    spec: Spec,
    /// successful containers needed
    #[arg(long, default_value_t = 1)]
    completions: i32,
    /// containers running at once
    #[arg(long, default_value_t = 1)]
    parallelism: i32,
    /// failures before the job fails
    #[arg(long, default_value_t = 6)]
    backoff_limit: i32,
}

impl JobSpec {
    pub fn message(self) -> Result<v1::JobSpec> {
        let (template, placement) = self.spec.template()?;
        Ok(v1::JobSpec {
            template: template.into(),
            placement: placement.into(),
            completions: self.completions,
            parallelism: self.parallelism,
            backoff_limit: self.backoff_limit,
            ..Default::default()
        })
    }
}
