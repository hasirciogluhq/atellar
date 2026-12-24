use atellar_api::v1::{self, IngressProtocol};
use atellar_api::{MessageField, enum_name};
use atellar_auth::SYSTEM_NAMESPACE;
use atellar_store::ListOptions;
use connectrpc::ConnectError;

use crate::Hub;
use crate::acme::certificate_name;
use crate::api::{Api, api, valid_name};

impl Api for v1::Ingress {
    async fn prepare(&mut self, hub: &Hub) -> Result<(), ConnectError> {
        self.status = MessageField::none();
        validate(self)?;
        hub.check_unused(self).await?;
        hub.set_certificate_ready(self).await
    }

    async fn update(&mut self, old: &Self, hub: &Hub) -> Result<(), ConnectError> {
        validate(self)?;
        hub.check_unused(self).await?;
        self.status.clone_from(&old.status);
        hub.set_certificate_ready(self).await
    }
}

fn validate(ingress: &mut v1::Ingress) -> Result<(), ConnectError> {
    let invalid = |message: String| Err(ConnectError::invalid_argument(message));
    if ingress.protocol == IngressProtocol::Unspecified {
        ingress.protocol = IngressProtocol::Http.into();
    }
    if ingress.service.is_empty() || !(1..=65535).contains(&ingress.service_port) {
        return invalid("service and service_port are required".into());
    }
    if ingress.protocol == IngressProtocol::Http {
        if !valid_host(&ingress.host) {
            return invalid(format!("host {:?} is not a valid DNS name", ingress.host));
        }
        if ingress.path.is_empty() {
            ingress.path.push('/');
        }
        if !ingress.path.starts_with('/') {
            return invalid("path must start with /".into());
        }
        ingress.port = 0;
    } else if ingress.protocol == IngressProtocol::Tcp {
        let port = ingress.port;
        if !(1..=65535).contains(&port) || port == 80 || port == 443 {
            return invalid(format!("tcp port {port} is out of range or reserved for HTTP(S)"));
        }
        ingress.host.clear();
        ingress.path.clear();
    }
    Ok(())
}

/// Accepts DNS names made of valid labels.
fn valid_host(host: &str) -> bool {
    host.len() <= 253 && host.split('.').all(|label| valid_name(label).is_ok())
}

impl Hub {
    /// Refuses a host and path or a public TCP port that another Ingress uses:
    /// every ingress node serves every Ingress, so both are global.
    async fn check_unused(&self, ingress: &v1::Ingress) -> Result<(), ConnectError> {
        let same_protocol = ListOptions::field("protocol", enum_name(ingress.protocol));
        let others = self.table::<v1::Ingress>().list(&same_protocol).await?;
        let used = others.iter().find(|o| {
            (&o.meta.namespace, &o.meta.name) != (&ingress.meta.namespace, &ingress.meta.name)
                && (&o.host, &o.path, o.port) == (&ingress.host, &ingress.path, ingress.port)
        });
        let Some(other) = used else { return Ok(()) };
        let what = if ingress.protocol == IngressProtocol::Tcp {
            format!("port {}", ingress.port)
        } else {
            format!("{}{}", ingress.host, ingress.path)
        };
        let (namespace, name) = (&other.meta.namespace, &other.meta.name);
        Err(ConnectError::already_exists(format!("{what} is already used by ingress {namespace}/{name}")))
    }

    /// Marks an HTTP Ingress whose host already has a certificate, such as a
    /// second path on the same host.
    async fn set_certificate_ready(&self, ingress: &mut v1::Ingress) -> Result<(), ConnectError> {
        if ingress.protocol == IngressProtocol::Http {
            let name = certificate_name(&ingress.host);
            let certificate = self.table::<v1::Secret>().find(SYSTEM_NAMESPACE, &name).await?;
            ingress.status.get_or_insert_default().certificate_ready = certificate.is_some();
        }
        Ok(())
    }
}

api! { IngressService for Ingress {
    list: list_ingresses -> ListIngressesResponse,
    get: get_ingress,
    watch: watch_ingresses -> IngressEvent,
    create: create_ingress(CreateIngressRequest.ingress),
    update: update_ingress,
    delete: delete_ingress,
} }
