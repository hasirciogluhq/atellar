use atellar_api::v1::{self, NetworkType, ServiceMode};
use atellar_store::{ListOptions, Object as _};
use connectrpc::ConnectError;

use crate::Hub;
use crate::api::{Api, api, valid_name};

impl Api for v1::AccessGrant {
    async fn prepare(&mut self, hub: &Hub) -> Result<(), ConnectError> {
        if hub.network_type(&self.meta.namespace).await? != NetworkType::Private {
            let message = "an AccessGrant belongs into the Private namespace it opens; Default namespaces share one \
                           network and restrict it with NetworkPolicies";
            return Err(ConnectError::invalid_argument(message));
        }
        if self.from_namespace.is_empty() {
            return Err(ConnectError::invalid_argument("from_namespace is required"));
        }
        if hub.network_type(&self.from_namespace).await? != NetworkType::Default {
            let message = format!("from_namespace {:?} is Private; only Default namespaces can get access", {
                &self.from_namespace
            });
            return Err(ConnectError::invalid_argument(message));
        }
        if self.services.is_empty() {
            return Err(ConnectError::invalid_argument("at least one service is required"));
        }
        for v1::GrantedService { service, port, .. } in &self.services {
            valid_name(service).map_err(ConnectError::invalid_argument)?;
            if !(0..=65535).contains(port) {
                return Err(ConnectError::invalid_argument(format!("port {port} of {service} out of range")));
            }
        }
        Ok(())
    }

    async fn update(&mut self, _: &Self, hub: &Hub) -> Result<(), ConnectError> {
        self.prepare(hub).await
    }

    async fn written(&self, hub: &Hub) {
        // The namespace may have been deleted since `prepare` saw it; its own
        // `written` misses a grant that was stored later.
        if let Ok(None) = hub.table::<v1::Namespace>().find("", &self.from_namespace).await {
            if let Err(e) = hub.discard(Self::KIND, &self.meta.namespace, &self.meta.name).await {
                tracing::warn!("delete AccessGrant {}/{}: {e:#}", self.meta.namespace, self.meta.name);
            }
            return;
        }
        for granted in &self.services {
            hub.expose(&self.meta.namespace, &granted.service).await;
        }
    }
}

impl Hub {
    async fn network_type(&self, namespace: &str) -> Result<buffa::EnumValue<NetworkType>, ConnectError> {
        let found = self.table::<v1::Namespace>().find("", namespace).await?;
        let found = found.ok_or_else(|| ConnectError::invalid_argument(format!("there is no namespace {namespace:?}")));
        Ok(found?.network_type)
    }

    /// Gives a Service that an AccessGrant names its address in the Default
    /// domain, once. Runs after either was written, so the later one sees both.
    /// Without the address the Service still works: its name resolves to the
    /// containers.
    pub(crate) async fn expose(&self, namespace: &str, service: &str) {
        let expose = async {
            let services = self.table::<v1::Service>();
            let Some(found) = services.find(namespace, service).await? else { return Ok(()) };
            if found.mode != ServiceMode::Vip || !found.status.granted_ipv4.is_empty() {
                return Ok(());
            }
            let grants = self.table::<v1::AccessGrant>().list(&ListOptions::namespace(namespace)).await?;
            if !grants.iter().flat_map(|g| &g.services).any(|s| s.service == service) {
                return Ok(());
            }
            let (v4, v6) = self.default_service_ips().await?;
            let fill = |s: &mut v1::Service| {
                let status = s.status.get_or_insert_default();
                let unset = status.granted_ipv4.is_empty();
                if unset {
                    (status.granted_ipv4, status.granted_ipv6) = (v4.to_string(), v6.to_string());
                }
                unset
            };
            services.mutate(namespace, service, fill).await?;
            Ok::<_, ConnectError>(())
        };
        if let Err(e) = expose.await {
            tracing::warn!("address of the granted Service {namespace}/{service}: {e:#}");
        }
    }
}

api! { AccessGrantService for AccessGrant {
    list: list_access_grants -> ListAccessGrantsResponse,
    get: get_access_grant,
    watch: watch_access_grants -> AccessGrantEvent,
    create: create_access_grant(CreateAccessGrantRequest.access_grant),
    update: update_access_grant,
    delete: delete_access_grant,
} }
