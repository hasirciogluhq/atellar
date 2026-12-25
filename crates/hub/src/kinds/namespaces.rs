use atellar_api::v1::{self, NetworkType, RuntimeClass};
use atellar_auth::SYSTEM_NAMESPACE;
use atellar_store::{Kind, ListOptions};
use connectrpc::ConnectError;
use ipnet::IpNet;

use super::system_object;
use crate::Hub;
use crate::api::{Api, api};

impl Api for v1::Namespace {
    async fn prepare(&mut self, hub: &Hub) -> Result<(), ConnectError> {
        if self.network_type == NetworkType::Unspecified {
            self.network_type = NetworkType::Default.into();
        }
        if self.runtime_class == RuntimeClass::Unspecified {
            self.runtime_class = RuntimeClass::Runc.into();
        }
        if self.network_type == NetworkType::Private {
            dual_stack("cidrs", &self.cidrs)?;
            dual_stack("service_cidrs", &self.service_cidrs)?;
        } else if !self.cidrs.is_empty() || !self.service_cidrs.is_empty() {
            return Err(ConnectError::invalid_argument(
                "Default namespaces use the global pools; CIDRs are only for Private namespaces",
            ));
        }
        self.namespace_id = hub.next_namespace_id().await?;
        Ok(())
    }

    async fn update(&mut self, old: &Self, _: &Hub) -> Result<(), ConnectError> {
        if (self.network_type != old.network_type && self.network_type != NetworkType::Unspecified)
            || (self.namespace_id != old.namespace_id && self.namespace_id != 0)
            || (self.cidrs != old.cidrs && !self.cidrs.is_empty())
            || (self.service_cidrs != old.service_cidrs && !self.service_cidrs.is_empty())
        {
            return Err(ConnectError::invalid_argument("network type, ID and CIDRs of a namespace never change"));
        }
        self.network_type = old.network_type;
        self.namespace_id = old.namespace_id;
        self.cidrs.clone_from(&old.cidrs);
        self.service_cidrs.clone_from(&old.service_cidrs);
        Ok(())
    }

    /// Deletes everything inside the namespace first.
    async fn remove(&self, hub: &Hub) -> Result<(), ConnectError> {
        let name = &self.meta.name;
        if name == SYSTEM_NAMESPACE {
            return Err(system_object());
        }
        for &kind in Kind::ALL.iter().filter(|k| k.namespaced()) {
            for object in hub.store.list(kind, &ListOptions::namespace(name)).await? {
                hub.discard(kind, name, &object.meta().name).await?;
            }
        }
        // A later namespace of this name must not inherit its access.
        for grant in hub.store.list(Kind::AccessGrants, &ListOptions::field("from_namespace", name)).await? {
            hub.discard(Kind::AccessGrants, &grant.meta().namespace, &grant.meta().name).await?;
        }
        Ok(())
    }
}

/// Requires exactly one IPv4 and one IPv6 prefix.
fn dual_stack(field: &str, cidrs: &[String]) -> Result<(), ConnectError> {
    for cidr in cidrs {
        if !cidr.parse::<IpNet>().is_ok_and(|p| p == p.trunc()) {
            return Err(ConnectError::invalid_argument(format!("{field}: {cidr:?} is not a network prefix")));
        }
    }
    if cidrs.len() == 2 && matches!(prefixes(cidrs), (Some(_), Some(_))) {
        return Ok(());
    }
    Err(ConnectError::invalid_argument(format!("{field}: want one IPv4 and one IPv6 prefix (dual stack is mandatory)")))
}

/// The IPv4 and the IPv6 prefix of a namespace's CIDR list.
pub(crate) fn prefixes(cidrs: &[String]) -> (Option<IpNet>, Option<IpNet>) {
    let of = |v4: bool| cidrs.iter().filter_map(|c| c.parse().ok()).find(|p: &IpNet| p.addr().is_ipv4() == v4);
    (of(true), of(false))
}

api! { NamespaceService for Namespace {
    list: list_namespaces -> ListNamespacesResponse,
    get: get_namespace,
    watch: watch_namespaces -> NamespaceEvent,
    create: create_namespace(CreateNamespaceRequest.namespace),
    update: update_namespace,
    delete: delete_namespace,
} }
