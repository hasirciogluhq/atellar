use std::sync::Arc;
use std::time::{Duration, SystemTime};

use atellar_api::v1::{self, JoinTokenKind};
use atellar_api::{system_time, timestamp};
use atellar_auth::{Verb, hash, new_secret};
use atellar_store::{Error, Kind};
use connectrpc::{ConnectError, RequestContext, ServiceRequest, ServiceResult};

use crate::Hub;
use crate::api::{Api, api, own_request, valid_name};

const DEFAULT_TTL: Duration = Duration::from_secs(24 * 3600);

/// Named by the hash of their secret, which only the create call returns.
impl Api for v1::JoinToken {
    async fn update(&mut self, old: &Self, _: &Hub) -> Result<(), ConnectError> {
        self.kind = old.kind;
        self.cluster.clone_from(&old.cluster);
        self.uses = old.uses;
        Ok(())
    }
}

impl Hub {
    /// Checks and uses a join token of the given kind.
    pub(crate) async fn consume_token(
        &self,
        secret: &str,
        kind: JoinTokenKind,
    ) -> Result<Arc<v1::JoinToken>, ConnectError> {
        let mut valid = false;
        let tokens = self.table::<v1::JoinToken>();
        let hash = hash(secret);
        let used = tokens.mutate("", &hash, |t| {
            valid = t.kind == kind
                && SystemTime::now() < system_time(&t.expire_time)
                && (t.max_uses == 0 || t.uses < t.max_uses);
            t.uses += i32::from(valid);
            valid
        });
        match used.await {
            Ok(token) if valid => Ok(token),
            Ok(_) | Err(Error::NotFound) => {
                Err(ConnectError::permission_denied("join token is invalid, expired or used up"))
            }
            Err(e) => Err(e.into()),
        }
    }
}

api! { JoinTokenService for JoinToken {
    list: list_join_tokens -> ListJoinTokensResponse,
    get: get_join_token,
    watch: watch_join_tokens -> JoinTokenEvent,
    update: update_join_token,
    delete: delete_join_token,
    other: {
        async fn create_join_token(
            &self,
            ctx: RequestContext,
            request: ServiceRequest<'_, v1::CreateJoinTokenRequest>,
        ) -> ServiceResult<v1::CreateJoinTokenResponse> {
            let req = request.to_owned_message();
            let secret = new_secret();
            let name = hash(&secret);
            self.write(&ctx, (String::new(), name.clone()), |hub, caller| async move {
                hub.access(&caller).await?.check("join_tokens", Verb::Write, "")?;
                let invalid = |message: String| Err(ConnectError::invalid_argument(message));
                let Some(mut token) = req.join_token.into_option() else {
                    return invalid("join_token is required".into());
                };
                if let Err(e) = valid_name(&token.cluster) {
                    return invalid(format!("cluster: {e}"));
                }
                if token.kind == JoinTokenKind::Node {
                    hub.store.get(Kind::Clusters, "", &token.cluster).await?;
                } else if token.kind != JoinTokenKind::Manager {
                    return invalid("kind must be node or manager".into());
                }
                if !token.expire_time.is_set() {
                    token.expire_time = timestamp(SystemTime::now() + DEFAULT_TTL).into();
                }
                let labels = std::mem::take(&mut token.meta.get_or_insert_default().labels);
                token.meta = v1::Meta { name: name.clone(), labels, ..Default::default() }.into();
                token.uses = 0;
                let token = hub.table().create(token, &own_request(&caller, &req.request_id)).await?;
                // A repeated request gets the first token, whose secret is gone.
                if token.meta.name != name {
                    return Err(ConnectError::already_exists("this request already created a join token"));
                }
                Ok(v1::CreateJoinTokenResponse {
                    join_token: Arc::unwrap_or_clone(token).into(),
                    secret,
                    ca_cert_hash: hub.ca.hash().to_string(),
                    ..Default::default()
                })
            })
            .await
        }
    }
} }
