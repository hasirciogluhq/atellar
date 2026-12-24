use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use atellar_api::v1::{self, SubjectType};
use atellar_api::{enum_name, system_time};
use atellar_auth::{Action, Authenticator, Principal, Verb, allows, principal};
use atellar_store::{Error, ListOptions};
use connectrpc::{ConnectError, RequestContext};

use crate::Hub;

/// What a caller may do in each namespace.
pub(crate) struct Access {
    name: String,
    /// Scopes with the namespace they are limited to, if any.
    grants: Vec<(String, Vec<String>)>,
}

impl Access {
    pub fn allows(&self, table: &str, verb: Verb, namespace: &str) -> bool {
        self.in_namespace(namespace).any(|scopes| allows(scopes, Action::Kind(table, verb)))
    }

    /// Denies by default. An empty namespace means the whole installation.
    pub fn check(&self, table: &str, verb: Verb, namespace: &str) -> Result<(), ConnectError> {
        if self.allows(table, verb, namespace) {
            return Ok(());
        }
        Err(ConnectError::permission_denied(format!("{} may not {} {table}", self.name, verb.as_str())))
    }

    /// The scopes granted in every namespace.
    pub fn scopes(&self) -> Vec<String> {
        self.in_namespace("").flatten().cloned().collect()
    }

    fn in_namespace(&self, namespace: &str) -> impl Iterator<Item = &Vec<String>> {
        self.grants.iter().filter(move |(ns, _)| ns.is_empty() || ns == namespace).map(|(_, scopes)| scopes)
    }
}

pub(crate) fn caller(ctx: &RequestContext) -> Result<Arc<Principal>, ConnectError> {
    principal(ctx).cloned().ok_or_else(|| ConnectError::unauthenticated("not authenticated"))
}

impl Hub {
    pub(crate) async fn access(&self, caller: &Principal) -> Result<Access, ConnectError> {
        let name = caller.name.clone();
        if let Some(scopes) = caller.scopes {
            let scopes = scopes.iter().map(|s| (*s).to_owned()).collect();
            return Ok(Access { name, grants: vec![(String::new(), scopes)] });
        }
        let of_caller =
            ListOptions::field("subject_type", enum_name(caller.ty.into())).and_field("subject", caller.name.as_str());
        let mut grants = Vec::new();
        for binding in self.table::<v1::RoleBinding>().list(&of_caller).await? {
            if let Some(role) = self.table::<v1::Role>().find("", &binding.role).await? {
                grants.push((binding.scope_namespace.clone(), role.scopes.clone()));
            }
        }
        Ok(Access { name, grants })
    }

    /// Checks one action of the caller of a request.
    pub(crate) async fn authorize(
        &self,
        ctx: &RequestContext,
        table: &str,
        verb: Verb,
        namespace: &str,
    ) -> Result<(), ConnectError> {
        self.access(&*caller(ctx)?).await?.check(table, verb, namespace)
    }
}

#[async_trait]
impl Authenticator for Hub {
    async fn authenticate(&self, credential: &str) -> Result<Principal, atellar_auth::Error> {
        use atellar_auth::Error::Invalid;

        if atellar_auth::equal(credential, &self.config.admin_token) {
            return Ok(Principal {
                ty: SubjectType::User,
                name: "admin".into(),
                cluster: String::new(),
                scopes: Some(atellar_auth::ADMIN_SCOPES),
                key_hash: None,
                expires: None,
            });
        }
        // Node and workload tokens are only accepted by Managers.
        if atellar_auth::is_signed(credential) {
            return Err(Invalid);
        }
        let key = self.table::<v1::ApiKey>().get("", &atellar_auth::hash(credential)).await.map_err(unknown)?;
        let expires = system_time(&key.expire_time);
        if SystemTime::now() >= expires {
            return Err(Invalid);
        }
        let ty = key.subject_type.as_known().ok_or(Invalid)?;
        let (cluster, scopes) = match ty {
            SubjectType::Manager => (key.subject.clone(), Some(atellar_auth::MANAGER_SCOPES)),
            SubjectType::User => {
                if self.table::<v1::User>().get("", &key.subject).await.map_err(unknown)?.disabled {
                    return Err(Invalid);
                }
                (String::new(), None)
            }
            SubjectType::Automation => (String::new(), None),
            _ => return Err(Invalid),
        };
        Ok(Principal {
            ty,
            name: key.subject.clone(),
            cluster,
            scopes,
            key_hash: Some(key.meta.name.clone()),
            expires: Some(expires),
        })
    }
}

fn unknown(e: Error) -> atellar_auth::Error {
    match e {
        Error::NotFound => atellar_auth::Error::Invalid,
        e => atellar_auth::Error::Backend(e.into()),
    }
}
