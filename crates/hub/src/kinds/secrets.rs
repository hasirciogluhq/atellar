use atellar_api::v1;
use atellar_store::ListOptions;
use connectrpc::ConnectError;

use super::configs::versions;
use crate::Hub;
use crate::api::{Api, api};

versions!(Secret, SecretRevision);

/// Sealed before they reach the store and opened for readers, who need the
/// secrets:read scope.
impl Api for v1::Secret {
    async fn prepare(&mut self, hub: &Hub) -> Result<(), ConnectError> {
        hub.crypt.seal_secret(self);
        record(self, None);
        Ok(())
    }

    /// Values that stay the same keep their sealed form, which is different
    /// every time.
    async fn update(&mut self, old: &Self, hub: &Hub) -> Result<(), ConnectError> {
        for (key, value) in &mut self.data {
            *value = match old.data.get(key) {
                Some(sealed) if hub.crypt.open(sealed).is_ok_and(|plain| plain == *value) => sealed.clone(),
                _ => hub.crypt.seal(value),
            };
        }
        record(self, Some(old));
        Ok(())
    }

    /// Ingresses show whether the certificate in their Secret is good.
    async fn written(&self, hub: &Hub) {
        let refresh = async {
            let mut ingresses =
                hub.table::<v1::Ingress>().list(&ListOptions::namespace(self.meta.namespace.clone())).await?;
            ingresses.retain(|i| i.tls_secret == self.meta.name);
            hub.refresh_certificates(&ingresses).await
        };
        if let Err(e) = refresh.await {
            tracing::warn!(namespace = self.meta.namespace, name = self.meta.name, "certificates of Ingresses: {e:#}");
        }
    }

    fn view(&mut self, hub: &Hub) {
        hub.crypt.open_secret(self);
        self.history.iter_mut().flat_map(|r| r.data.values_mut()).for_each(Vec::clear);
    }
}

api! { SecretService for Secret {
    list: list_secrets -> ListSecretsResponse,
    get: get_secret,
    watch: watch_secrets -> SecretEvent,
    create: create_secret(CreateSecretRequest.secret),
    update: update_secret,
    delete: delete_secret,
    other: {
        async fn rollback_secret(
            &self,
            ctx: connectrpc::RequestContext,
            request: connectrpc::ServiceRequest<'_, v1::RollbackSecretRequest>,
        ) -> connectrpc::ServiceResult<v1::Secret> {
            let req = request.to_owned_message();
            rollback(self, &ctx, (req.namespace, req.name, req.version)).await
        }
    }
} }
