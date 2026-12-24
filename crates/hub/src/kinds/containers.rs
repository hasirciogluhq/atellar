use atellar_api::v1::{self, ContainerPhase, FailurePolicy, RestartPolicy};
use atellar_auth::SYSTEM_NAMESPACE;
use connectrpc::{ConnectError, RequestContext, ServiceRequest, ServiceResult, ServiceStream};
use v1::__buffa::oneof::env_var;
use v1::__buffa::oneof::mount::Source;
use v1::__buffa::oneof::probe::Handler;

use crate::Hub;
use crate::api::{Api, api, valid_name};

impl Api for v1::Container {
    async fn prepare(&mut self, hub: &Hub) -> Result<(), ConnectError> {
        validate_spec(&self.meta.namespace, self.spec.get_or_insert_default())?;
        if self.failure_policy == FailurePolicy::Unspecified {
            self.failure_policy = FailurePolicy::Reschedule.into();
        }
        self.owner.clear();
        self.revision.clear();
        self.status = v1::ContainerStatus {
            phase: ContainerPhase::Pending.into(),
            cluster: hub.place(&self.placement).await?,
            ..Default::default()
        }
        .into();
        Ok(())
    }

    /// A changed spec makes the Manager recreate the container in place.
    async fn update(&mut self, old: &Self, _: &Hub) -> Result<(), ConnectError> {
        if !old.owner.is_empty() && old.spec != self.spec {
            return Err(ConnectError::invalid_argument(format!(
                "container {} is managed by {}; change the workload instead",
                old.meta.name, old.owner
            )));
        }
        validate_spec(&old.meta.namespace, self.spec.get_or_insert_default())?;
        *self = Self { meta: self.meta.take().into(), spec: self.spec.take().into(), ..old.clone() };
        Ok(())
    }

    /// Deleting a workload's container makes its Manager replace it.
    async fn remove(&self, hub: &Hub) -> Result<(), ConnectError> {
        if !self.owner.is_empty() {
            let (namespace, name) = (self.meta.namespace.clone(), self.meta.name.clone());
            hub.deliver(&self.status.cluster, v1::ContainerGone { namespace, name, ..Default::default() }).await;
        }
        Ok(())
    }

    fn spec(&self) -> Option<&v1::ContainerSpec> {
        Some(&self.spec)
    }
}

/// Checks a container spec and fills its defaults. Host access is only allowed
/// in the system namespace.
pub(super) fn validate_spec(namespace: &str, spec: &mut v1::ContainerSpec) -> Result<(), ConnectError> {
    let invalid = |message: String| Err(ConnectError::invalid_argument(message));
    if spec.image.is_empty() {
        return invalid("image is required".into());
    }
    let system = namespace == SYSTEM_NAMESPACE;
    if (spec.host_network || spec.privileged) && !system {
        return invalid(format!("host network and privileged containers are only allowed in {SYSTEM_NAMESPACE}"));
    }
    let env = spec.env.iter().filter_map(|e| match e.source.as_ref()? {
        env_var::Source::Config(r) | env_var::Source::Secret(r) => Some(&r.name),
        env_var::Source::Value(_) => None,
    });
    let mounted = spec.mounts.iter().filter_map(|m| match m.source.as_ref()? {
        Source::Config(r) | Source::Secret(r) => Some(&r.name),
        Source::HostPath(_) => None,
    });
    // Other names are not in the API: the Manager uses them for credentials.
    if let Some(Err(e)) = env.chain(mounted).map(|name| valid_name(name)).find(Result::is_err) {
        return invalid(format!("Config or Secret: {e}"));
    }
    for mount in &spec.mounts {
        if !mount.path.starts_with('/') {
            return invalid(format!("mount path {:?} must be absolute", mount.path));
        }
        if matches!(&mount.source, Some(Source::HostPath(path)) if !path.is_empty()) && !system {
            return invalid(format!("hostPath mounts are only allowed in {SYSTEM_NAMESPACE}"));
        }
    }
    for probe in [&spec.startup_probe, &spec.liveness_probe, &spec.readiness_probe] {
        let port = match &probe.handler {
            Some(Handler::Exec(exec)) if exec.command.is_empty() => {
                return invalid("exec probe needs a command".into());
            }
            Some(Handler::Http(http)) => http.port,
            Some(Handler::Tcp(tcp)) => tcp.port,
            _ => continue,
        };
        if !(1..=65535).contains(&port) {
            return invalid(format!("probe port {port} out of range"));
        }
    }
    let r = &spec.resources;
    if (r.cpu_limit_millis != 0 && r.cpu_limit_millis < r.cpu_request_millis)
        || (r.memory_limit_bytes != 0 && r.memory_limit_bytes < r.memory_request_bytes)
    {
        return invalid("resource limits must not be below requests".into());
    }
    if spec.restart_policy == RestartPolicy::Unspecified {
        spec.restart_policy = RestartPolicy::Always.into();
    }
    Ok(())
}

/// Checks the container spec of a workload's template.
pub(super) fn validate_template(namespace: &str, template: &mut v1::Template) -> Result<(), ConnectError> {
    validate_spec(namespace, template.spec.get_or_insert_default())
}

api! { ContainerService for Container {
    list: list_containers -> ListContainersResponse,
    get: get_container,
    watch: watch_containers -> ContainerEvent,
    create: create_container(CreateContainerRequest.container),
    update: update_container,
    delete: delete_container,
    other: {
        async fn logs(
            &self,
            ctx: RequestContext,
            request: ServiceRequest<'_, v1::LogsRequest>,
        ) -> ServiceResult<ServiceStream<v1::LogLine>> {
            self.container_logs(&ctx, request.to_owned_message()).await
        }
    }
} }
