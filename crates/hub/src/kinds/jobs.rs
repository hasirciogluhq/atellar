use atellar_api::v1::{self, JobPhase, RestartPolicy};
use connectrpc::ConnectError;

use super::containers::{validate_count, validate_template};
use crate::Hub;
use crate::api::{Api, api};

impl Api for v1::Job {
    async fn prepare(&mut self, hub: &Hub) -> Result<(), ConnectError> {
        validate_job_spec(&self.meta.namespace, self.spec.get_or_insert_default())?;
        self.owner.clear();
        self.status = v1::JobStatus {
            cluster: hub.place(&self.spec.placement, &self.spec.template.spec).await?,
            phase: JobPhase::Running.into(),
            ..Default::default()
        }
        .into();
        Ok(())
    }

    /// A Job's spec is fixed once it runs.
    async fn update(&mut self, old: &Self, _: &Hub) -> Result<(), ConnectError> {
        *self = Self { meta: self.meta.take().into(), ..old.clone() };
        Ok(())
    }

    fn spec(&self) -> Option<&v1::ContainerSpec> {
        Some(&self.spec.template.spec)
    }
}

pub(super) fn validate_job_spec(namespace: &str, spec: &mut v1::JobSpec) -> Result<(), ConnectError> {
    let counts =
        [("completions", spec.completions), ("parallelism", spec.parallelism), ("backoffLimit", spec.backoff_limit)];
    for (what, count) in counts {
        validate_count(what, count)?;
    }
    for (value, default) in [(&mut spec.completions, 1), (&mut spec.parallelism, 1), (&mut spec.backoff_limit, 6)] {
        if *value == 0 {
            *value = default;
        }
    }
    let template = spec.template.get_or_insert_default();
    let container = template.spec.get_or_insert_default();
    if container.restart_policy == RestartPolicy::Always {
        return Err(ConnectError::invalid_argument("job containers cannot use restart policy always"));
    }
    if container.restart_policy == RestartPolicy::Unspecified {
        container.restart_policy = RestartPolicy::No.into();
    }
    validate_template(namespace, template)
}

api! { JobService for Job {
    list: list_jobs -> ListJobsResponse,
    get: get_job,
    watch: watch_jobs -> JobEvent,
    create: create_job(CreateJobRequest.job),
    update: update_job,
    delete: delete_job,
} }
