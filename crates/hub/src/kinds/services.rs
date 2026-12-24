use std::collections::HashSet;
use std::net::IpAddr;

use atellar_api::Enumeration;
use atellar_api::v1::{self, NetworkType, Protocol, ServiceMode};
use atellar_ipam::nth;
use connectrpc::ConnectError;
use ipnet::IpNet;

use super::prefixes;
use crate::Hub;
use crate::api::{Api, api};

impl Api for v1::Service {
    async fn prepare(&mut self, hub: &Hub) -> Result<(), ConnectError> {
        if self.mode == ServiceMode::Unspecified {
            self.mode = ServiceMode::Vip.into();
        }
        validate_ports(&mut self.ports)?;
        let mut status = v1::ServiceStatus::default();
        if self.mode == ServiceMode::Vip {
            let (v4, v6) = hub.allocate_service_ips(&self.meta.namespace).await?;
            (status.ipv4, status.ipv6) = (v4.to_string(), v6.to_string());
        }
        self.status = status.into();
        Ok(())
    }

    async fn update(&mut self, old: &Self, _: &Hub) -> Result<(), ConnectError> {
        if self.mode != old.mode && self.mode != ServiceMode::Unspecified {
            return Err(ConnectError::invalid_argument("the mode of a Service never changes"));
        }
        self.mode = old.mode;
        self.status.clone_from(&old.status);
        validate_ports(&mut self.ports)
    }
}

fn validate_ports(ports: &mut [v1::ServicePort]) -> Result<(), ConnectError> {
    if ports.is_empty() {
        return Err(ConnectError::invalid_argument("at least one port is required"));
    }
    let mut seen = HashSet::new();
    for p in ports {
        if p.protocol == Protocol::Unspecified {
            p.protocol = Protocol::Tcp.into();
        }
        if p.target_port == 0 {
            p.target_port = p.port;
        }
        let range = 1..=65535;
        if !range.contains(&p.port) || !range.contains(&p.target_port) {
            return Err(ConnectError::invalid_argument(format!("port {} -> {} out of range", p.port, p.target_port)));
        }
        let protocol = p.protocol.as_known().map_or_else(|| p.protocol.to_i32().to_string(), |p| p.proto_name().into());
        let port = format!("{}/{protocol}", p.port);
        if seen.contains(&port) {
            return Err(ConnectError::invalid_argument(format!("duplicate port {port}")));
        }
        seen.insert(port);
    }
    Ok(())
}

impl Hub {
    /// Takes the next ServiceIP pair: from the global service pools for Default
    /// namespaces, from the namespace's service CIDRs for Private ones. The
    /// counters never repeat, so the address of a deleted Service is not handed
    /// out again while the pool lasts.
    async fn allocate_service_ips(&self, namespace: &str) -> Result<(IpAddr, IpAddr), ConnectError> {
        let namespace = self.table::<v1::Namespace>().get("", namespace).await?;
        let (v4, v6, scope) = if namespace.network_type == NetworkType::Private {
            let (v4, v6) = prefixes(&namespace.service_cidrs);
            (v4, v6, namespace.namespace_id.to_string())
        } else {
            let config = &self.config;
            (Some(config.service_pool_v4.into()), Some(config.service_pool_v6.into()), "default".to_owned())
        };
        let (Some(v4), Some(v6)) = (v4, v6) else {
            return Err(ConnectError::internal("the namespace has no service CIDRs"));
        };
        Ok((self.next_ip(&format!("svc4/{scope}"), v4).await?, self.next_ip(&format!("svc6/{scope}"), v6).await?))
    }

    /// The next address of `pool` from a counter, skipping the network address.
    pub(crate) async fn next_ip(&self, counter: &str, pool: IpNet) -> Result<IpAddr, ConnectError> {
        let n = self.store.next(counter).await?;
        nth(pool, n as u64).map_err(|e| ConnectError::invalid_argument(format!("pool {pool}: {e}")))
    }
}

api! { ServiceService for Service {
    list: list_services -> ListServicesResponse,
    get: get_service,
    watch: watch_services -> ServiceEvent,
    create: create_service(CreateServiceRequest.service),
    update: update_service,
    delete: delete_service,
} }
