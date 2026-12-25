use atellar_api::v1::{self, NetworkType, RuntimeClass};
use atellar_auth::{SYSTEM_NAMESPACE, Verb};
use atellar_store::{Kind, ListOptions};
use connectrpc::ConnectError;
use ipnet::IpNet;

use super::containers::validate_public_ports;
use super::system_object;
use crate::Hub;
use crate::access::Access;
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
        allowed_ports(&mut self.public_ports)?;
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
        allowed_ports(&mut self.public_ports)?;
        self.network_type = old.network_type;
        self.namespace_id = old.namespace_id;
        self.cidrs.clone_from(&old.cidrs);
        self.service_cidrs.clone_from(&old.service_cidrs);
        Ok(())
    }

    /// Who else writes namespaces does not open the nodes to the internet.
    async fn authorize(&self, old: Option<&Self>, access: &Access, _: &Hub) -> Result<(), ConnectError> {
        if self.public_ports == old.map_or(&[][..], |old| &old.public_ports) {
            return Ok(());
        }
        access.check("public_ports", Verb::Write, "")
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
        hub.close_grants(name).await
    }

    /// A grant may have come between `remove` and the delete.
    async fn written(&self, hub: &Hub) {
        let name = &self.meta.name;
        let closed = match hub.table::<Self>().find("", name).await {
            Ok(None) => hub.close_grants(name).await,
            found => found.map(drop).map_err(Into::into),
        };
        if let Err(e) = closed {
            tracing::warn!("delete the AccessGrants to namespace {name}: {e:#}");
        }
    }
}

impl Hub {
    /// Deletes the AccessGrants to a namespace: a later one of this name must not
    /// inherit its access.
    async fn close_grants(&self, name: &str) -> Result<(), ConnectError> {
        for grant in self.store.list(Kind::AccessGrants, &ListOptions::field("from_namespace", name)).await? {
            self.discard(Kind::AccessGrants, &grant.meta().namespace, &grant.meta().name).await?;
        }
        Ok(())
    }
}

/// Checks the public ports that a namespace may open.
fn allowed_ports(ports: &mut [v1::PublicPort]) -> Result<(), ConnectError> {
    if ports.iter().any(|p| p.target_port != 0) {
        return Err(ConnectError::invalid_argument("only containers say which of their ports a public port leads to"));
    }
    validate_public_ports(ports).map_err(ConnectError::invalid_argument)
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
