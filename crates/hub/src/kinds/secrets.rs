use atellar_api::v1;
use connectrpc::ConnectError;

use crate::Hub;
use crate::api::{Api, api};

/// Sealed before they reach the store and opened for readers, who need the
/// secrets:read scope.
impl Api for v1::Secret {
    async fn prepare(&mut self, hub: &Hub) -> Result<(), ConnectError> {
        hub.crypt.seal_secret(self);
        Ok(())
    }

    async fn update(&mut self, _: &Self, hub: &Hub) -> Result<(), ConnectError> {
        self.prepare(hub).await
    }

    fn view(&mut self, hub: &Hub) {
        hub.crypt.open_secret(self);
    }
}

api! { SecretService for Secret {
    list: list_secrets -> ListSecretsResponse,
    get: get_secret,
    watch: watch_secrets -> SecretEvent,
    create: create_secret(CreateSecretRequest.secret),
    update: update_secret,
    delete: delete_secret,
} }
