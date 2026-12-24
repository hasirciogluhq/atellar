use atellar_api::v1;
use connectrpc::ConnectError;
use ipnet::IpNet;

use crate::Hub;
use crate::api::{Api, api};

/// Only in Default namespaces: Private ones are isolated by their own routing
/// domain.
impl Api for v1::NetworkPolicy {
    async fn prepare(&mut self, hub: &Hub) -> Result<(), ConnectError> {
        let namespace = hub.table::<v1::Namespace>().get("", &self.meta.namespace).await?;
        if namespace.network_type != v1::NetworkType::Default {
            return Err(ConnectError::invalid_argument("NetworkPolicy applies to Default namespaces only"));
        }
        for rule in self.ingress.iter_mut().chain(&mut self.egress) {
            for cidr in rule.peers.iter().map(|p| &p.cidr).filter(|c| !c.is_empty()) {
                if let Err(e) = cidr.parse::<IpNet>() {
                    return Err(ConnectError::invalid_argument(format!("peer cidr {cidr:?}: {e}")));
                }
            }
            for port in &mut rule.ports {
                if !(0..=65535).contains(&port.port) {
                    return Err(ConnectError::invalid_argument(format!("port {} out of range", port.port)));
                }
                if port.protocol == v1::Protocol::Unspecified {
                    port.protocol = v1::Protocol::Tcp.into();
                }
            }
        }
        Ok(())
    }

    async fn update(&mut self, _: &Self, hub: &Hub) -> Result<(), ConnectError> {
        self.prepare(hub).await
    }
}

api! { NetworkPolicyService for NetworkPolicy {
    list: list_network_policies -> ListNetworkPoliciesResponse,
    get: get_network_policy,
    watch: watch_network_policies -> NetworkPolicyEvent,
    create: create_network_policy(CreateNetworkPolicyRequest.network_policy),
    update: update_network_policy,
    delete: delete_network_policy,
} }
