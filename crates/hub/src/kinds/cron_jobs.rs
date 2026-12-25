use atellar_api::v1::{self, ConcurrencyPolicy};
use atellar_cron::Schedule;
use connectrpc::ConnectError;

use super::jobs::validate_job_spec;
use crate::Hub;
use crate::api::{Api, api};

impl Api for v1::CronJob {
    async fn prepare(&mut self, hub: &Hub) -> Result<(), ConnectError> {
        validate(self)?;
        let cluster = hub.place(&self.job.placement, &self.job.template.spec).await?;
        self.status = v1::CronJobStatus { cluster, ..Default::default() }.into();
        Ok(())
    }

    async fn update(&mut self, old: &Self, _: &Hub) -> Result<(), ConnectError> {
        self.status.clone_from(&old.status);
        validate(self)
    }

    fn spec(&self) -> Option<&v1::ContainerSpec> {
        Some(&self.job.template.spec)
    }
}

fn validate(cron_job: &mut v1::CronJob) -> Result<(), ConnectError> {
    if let Err(e) = cron_job.schedule.parse::<Schedule>() {
        return Err(ConnectError::invalid_argument(e.to_string()));
    }
    if cron_job.concurrency_policy == ConcurrencyPolicy::Unspecified {
        cron_job.concurrency_policy = ConcurrencyPolicy::Allow.into();
    }
    if !cron_job.job.is_set() {
        return Err(ConnectError::invalid_argument("job is required"));
    }
    validate_job_spec(&cron_job.meta.namespace, cron_job.job.get_or_insert_default())
}

api! { CronJobService for CronJob {
    list: list_cron_jobs -> ListCronJobsResponse,
    get: get_cron_job,
    watch: watch_cron_jobs -> CronJobEvent,
    create: create_cron_job(CreateCronJobRequest.cron_job),
    update: update_cron_job,
    delete: delete_cron_job,
} }
