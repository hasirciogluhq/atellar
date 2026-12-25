use std::sync::Arc;
use std::time::SystemTime;

use atellar_api::timestamp;
use atellar_api::v1::{self, SubjectType};
use atellar_auth::{KEY_TTL, Verb, hash, new_secret};
use atellar_store::{Kind, Result};
use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};

use crate::Hub;
use crate::access::caller;
use crate::api::{Api, api, valid_name};

/// Named by the hash of their secret, so authentication is one read.
impl Api for v1::ApiKey {
    async fn update(&mut self, old: &Self, _: &Hub) -> Result<(), ConnectError> {
        *self = Self { meta: self.meta.take().into(), ..old.clone() };
        Ok(())
    }
}

impl Hub {
    /// Stores a new random key of a subject and returns it with its secret.
    pub(crate) async fn issue_key(
        &self,
        subject_type: SubjectType,
        subject: &str,
        labels: buffa::Map<String, String>,
    ) -> Result<v1::CreateApiKeyResponse> {
        let secret = new_secret();
        let key = self.store_key(subject_type, subject, &secret, labels).await?;
        Ok(v1::CreateApiKeyResponse { api_key: Arc::unwrap_or_clone(key).into(), secret, ..Default::default() })
    }

    /// Stores the hash of a credential of a subject.
    pub(crate) async fn store_key(
        &self,
        subject_type: SubjectType,
        subject: &str,
        secret: &str,
        labels: buffa::Map<String, String>,
    ) -> Result<Arc<v1::ApiKey>> {
        let key = v1::ApiKey {
            meta: v1::Meta { name: hash(secret), labels, ..Default::default() }.into(),
            subject_type: subject_type.into(),
            subject: subject.to_owned(),
            expire_time: timestamp(SystemTime::now() + KEY_TTL).into(),
            ..Default::default()
        };
        self.table().create(key, "").await
    }
}

api! { ApiKeyService for ApiKey {
    list: list_api_keys -> ListApiKeysResponse,
    get: get_api_key,
    watch: watch_api_keys -> ApiKeyEvent,
    update: update_api_key,
    delete: delete_api_key,
    other: {
        async fn create_api_key(
            &self,
            ctx: RequestContext,
            request: ServiceRequest<'_, v1::CreateApiKeyRequest>,
        ) -> ServiceResult<v1::CreateApiKeyResponse> {
            let key = request.to_owned_message().api_key;
            self.write(&ctx, (key.meta.namespace.clone(), key.meta.name.clone()), |hub, caller| async move {
                let access = hub.access(&caller).await?;
                access.check("api_keys", Verb::Write, "")?;
                let ty = match key.subject_type.as_known() {
                    Some(SubjectType::User) => {
                        hub.store.get(Kind::Users, "", &key.subject).await?;
                        SubjectType::User
                    }
                    Some(SubjectType::Automation) => {
                        valid_name(&key.subject).map_err(ConnectError::invalid_argument)?;
                        SubjectType::Automation
                    }
                    _ => return Err(ConnectError::invalid_argument("API keys are created for users and automations")),
                };
                access.check_covers_all(&hub.grants(ty, &key.subject).await?)?;
                Ok(hub.issue_key(ty, &key.subject, key.meta.labels.clone()).await?)
            })
            .await
        }

        async fn who_am_i(
            &self,
            ctx: RequestContext,
            _: ServiceRequest<'_, v1::WhoAmIRequest>,
        ) -> ServiceResult<v1::WhoAmIResponse> {
            let caller = caller(&ctx)?;
            Response::ok(v1::WhoAmIResponse {
                subject_type: caller.ty.into(),
                subject: caller.name.clone(),
                scopes: self.access(&caller).await?.scopes(),
                ..Default::default()
            })
        }

        async fn renew_api_key(
            &self,
            ctx: RequestContext,
            _: ServiceRequest<'_, v1::RenewApiKeyRequest>,
        ) -> ServiceResult<v1::CreateApiKeyResponse> {
            self.write(&ctx, Default::default(), |hub, caller| async move {
                if caller.key_hash.is_none() {
                    return Err(ConnectError::failed_precondition("this credential cannot be renewed"));
                }
                Ok(hub.issue_key(caller.ty, &caller.name, Default::default()).await?)
            })
            .await
        }
    }
} }
