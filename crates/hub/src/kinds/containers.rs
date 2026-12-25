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
            cluster: hub.place(&self.placement, &self.spec).await?,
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

/// More than any node has of a resource, and small enough to add up and to
/// convert into other units.
const MAX_AMOUNT: i64 = 1 << 45;

/// How many containers one workload may ask for; a Manager makes all of them
/// at once.
const MAX_CONTAINERS: i32 = 10_000;

/// Checks a number of containers.
pub(super) fn validate_count(what: &str, count: i32) -> Result<(), ConnectError> {
    if (0..=MAX_CONTAINERS).contains(&count) {
        return Ok(());
    }
    Err(ConnectError::invalid_argument(format!("{what} must be between 0 and {MAX_CONTAINERS}")))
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
    if spec.host_network && !spec.public_ports.is_empty() {
        return invalid("containers in the host's network have its ports; public ports are for the others".into());
    }
    validate_public_ports(&mut spec.public_ports).map_err(ConnectError::invalid_argument)?;
    for p in &spec.public_ports {
        let reserved = RESERVED_PORTS.iter().find(|(first, last, _)| *first <= *p.range().end() && *last >= p.port);
        if let Some((first, last, by)) = reserved {
            return invalid(format!("public port {p}: {first} to {last} of a node are for {by}"));
        }
    }
    let r = &spec.resources;
    let amounts = [
        ("cpu request", r.cpu_request_millis),
        ("cpu limit", r.cpu_limit_millis),
        ("memory request", r.memory_request_bytes),
        ("memory limit", r.memory_limit_bytes),
        ("pids limit", r.pids_limit),
        ("bandwidth", r.bandwidth_bps),
    ];
    if let Some((what, amount)) = amounts.into_iter().find(|(_, amount)| !(0..=MAX_AMOUNT).contains(amount)) {
        return invalid(format!("{what} {amount} out of range"));
    }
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

/// Ports that no container opens on a node, for TCP and UDP.
const RESERVED_PORTS: [(i32, i32, &str); 4] =
    [(22, 22, "SSH"), (7440, 7475, "Atellar"), (51820, 51820, "WireGuard"), (51900, 51999, "WireGuard relays")];

/// Checks public ports and fills their defaults.
pub(super) fn validate_public_ports(ports: &mut [v1::PublicPort]) -> Result<(), String> {
    let valid = |port: i32| (1..=65535).contains(&port);
    for p in ports.iter_mut() {
        if p.protocol == v1::Protocol::Unspecified {
            p.protocol = v1::Protocol::Tcp.into();
        }
        if !matches!(p.protocol.as_known(), Some(v1::Protocol::Tcp | v1::Protocol::Udp)) {
            return Err("the protocol of a public port is TCP or UDP".into());
        }
        if !valid(p.port) || (p.end_port != 0 && (!valid(p.end_port) || p.end_port < p.port)) {
            return Err(format!("public port {p} out of range"));
        }
        if p.target_port != 0 && (!valid(p.target_port) || p.end_port != 0) {
            return Err(format!("public port {p}: only a single port can lead to another one, from 1 to 65535"));
        }
    }
    let mut pairs = ports.iter().enumerate().flat_map(|(i, a)| ports[..i].iter().map(move |b| (a, b)));
    match pairs.find(|(a, b)| a.overlaps(b)) {
        Some((a, b)) => Err(format!("public ports {b} and {a} overlap")),
        None => Ok(()),
    }
}

/// Checks the container spec of a workload's template.
pub(super) fn validate_template(namespace: &str, template: &mut v1::Template) -> Result<(), ConnectError> {
    validate_spec(namespace, template.spec.get_or_insert_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_ports() {
        const TCP: v1::Protocol = v1::Protocol::Tcp;
        const UDP: v1::Protocol = v1::Protocol::Udp;
        let port = |port, end_port, target_port, protocol: v1::Protocol| v1::PublicPort {
            port,
            end_port,
            target_port,
            protocol: protocol.into(),
            ..Default::default()
        };
        for (ports, want) in [
            (vec![port(80, 0, 0, v1::Protocol::Unspecified), port(80, 0, 0, UDP), port(8080, 0, 80, TCP)], None),
            (vec![port(20000, 20999, 0, TCP), port(21000, 21000, 0, TCP)], None),
            (vec![port(0, 0, 0, TCP)], Some("public port 0/tcp out of range")),
            (vec![port(65535, 65536, 0, TCP)], Some("public port 65535-65536/tcp out of range")),
            (vec![port(90, 80, 0, TCP)], Some("public port 90-80/tcp out of range")),
            (vec![port(80, 90, 8080, TCP)], Some("only a single port can lead to another one")),
            (vec![port(80, 0, 70000, TCP)], Some("only a single port can lead to another one")),
            (vec![port(80, 90, 0, UDP), port(85, 0, 0, UDP)], Some("public ports 80-90/udp and 85/udp overlap")),
            (vec![port(22, 0, 0, TCP)], Some("for SSH")),
            (vec![port(7000, 8000, 0, TCP)], Some("7440 to 7475 of a node are for Atellar")),
            (vec![port(51820, 0, 80, UDP)], Some("for WireGuard")),
            (vec![port(51950, 0, 0, UDP)], Some("for WireGuard relays")),
        ] {
            let mut spec = v1::ContainerSpec { image: "a".into(), public_ports: ports.clone(), ..Default::default() };
            let error = validate_spec("web", &mut spec).err().and_then(|e| e.message);
            match want {
                None => assert_eq!(error, None, "{ports:?}"),
                Some(want) => assert!(error.as_ref().is_some_and(|e| e.contains(want)), "{ports:?}: {error:?}"),
            }
            assert!(spec.public_ports.iter().all(|p| want.is_some() || p.protocol != v1::Protocol::Unspecified));
        }
        let mut host = v1::ContainerSpec { image: "a".into(), host_network: true, ..Default::default() };
        host.public_ports = vec![port(80, 0, 0, TCP)];
        assert!(validate_spec(SYSTEM_NAMESPACE, &mut host).is_err());
    }

    #[test]
    fn amounts() {
        let resources = |f: fn(&mut v1::Resources)| {
            let mut resources = v1::Resources::default();
            f(&mut resources);
            resources
        };
        for (resources, valid) in [
            (resources(|_| ()), true),
            (resources(|r| (r.cpu_request_millis, r.cpu_limit_millis) = (500, 1000)), true),
            (resources(|r| (r.cpu_request_millis, r.cpu_limit_millis) = (1000, 500)), false),
            (resources(|r| r.memory_limit_bytes = 1 << 40), true),
            // Would make room for others on a full node.
            (resources(|r| r.cpu_request_millis = -1000), false),
            (resources(|r| r.memory_request_bytes = -1), false),
            // Would overflow.
            (resources(|r| r.cpu_limit_millis = i64::MAX), false),
            (resources(|r| r.memory_request_bytes = i64::MAX), false),
            (resources(|r| r.pids_limit = -1), false),
            (resources(|r| r.bandwidth_bps = -1), false),
        ] {
            let mut spec =
                v1::ContainerSpec { image: "a".into(), resources: resources.clone().into(), ..Default::default() };
            assert_eq!(validate_spec("web", &mut spec).is_ok(), valid, "{resources:?}");
        }
        for (count, valid) in [(0, true), (10_000, true), (-1, false), (i32::MAX, false)] {
            assert_eq!(validate_count("replicas", count).is_ok(), valid, "{count}");
        }
    }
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
