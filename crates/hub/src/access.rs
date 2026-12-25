use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use atellar_api::v1::{self, SubjectType};
use atellar_api::{enum_name, system_time};
use atellar_auth::{ADMIN_SCOPES, Action, Authenticator, Principal, Verb, allows, covers, principal};
use atellar_store::{AnyObject, Error, Kind, ListOptions, matches};
use connectrpc::{ConnectError, RequestContext};

use crate::Hub;
use crate::api::Api;

/// What a caller may do in each namespace.
#[derive(PartialEq)]
pub(crate) struct Access {
    name: String,
    /// Scopes with the namespace they are limited to, if any.
    grants: Vec<(String, Vec<String>)>,
}

impl Access {
    /// What the Hub itself may do for the objects of a namespace.
    pub fn system(namespace: &str) -> Self {
        let scopes = ADMIN_SCOPES.iter().map(|s| (*s).to_owned()).collect();
        Self { name: format!("namespace {namespace}"), grants: vec![(namespace.to_owned(), scopes)] }
    }

    fn everywhere(name: &str, scopes: &[&str]) -> Self {
        let scopes = scopes.iter().map(|s| (*s).to_owned()).collect();
        Self { name: name.to_owned(), grants: vec![(String::new(), scopes)] }
    }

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

    /// Denies unless every scope of `role` is granted, too.
    pub fn check_covers(&self, role: &v1::Role, namespace: &str) -> Result<(), ConnectError> {
        self.check_scopes(&role.scopes, namespace, || format!("hand out role {}", role.meta.name))
    }

    /// Denies unless everything `other` may do is granted, too.
    pub fn check_covers_all(&self, other: &Self) -> Result<(), ConnectError> {
        let act = || format!("act as {}", other.name);
        other.grants.iter().try_for_each(|(namespace, scopes)| self.check_scopes(scopes, namespace, act))
    }

    fn check_scopes(&self, scopes: &[String], namespace: &str, what: impl Fn() -> String) -> Result<(), ConnectError> {
        let held: Vec<_> = self.in_namespace(namespace).flatten().collect();
        match scopes.iter().find(|scope| !covers(&held, scope)) {
            None => Ok(()),
            Some(scope) => {
                let message = format!("{} may not {}: that grants {scope}", self.name, what());
                Err(ConnectError::permission_denied(message))
            }
        }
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
            return Ok(Access::everywhere(&name, scopes));
        }
        if caller.ty == SubjectType::Workload {
            let grants = self.workload_grant(&name, &caller.cluster).await?.into_iter().collect();
            return Ok(Access { name, grants });
        }
        self.grants(caller.ty, &name).await
    }

    /// What the role bindings of a user or automation allow.
    pub(crate) async fn grants(&self, ty: SubjectType, name: &str) -> Result<Access, ConnectError> {
        let of_subject = ListOptions::field("subject_type", enum_name(ty.into())).and_field("subject", name);
        let mut grants = Vec::new();
        for binding in self.table::<v1::RoleBinding>().list(&of_subject).await? {
            if let Some(role) = self.table::<v1::Role>().find("", &binding.role).await? {
                grants.push((binding.scope_namespace.clone(), role.scopes.clone()));
            }
        }
        Ok(Access { name: name.to_owned(), grants })
    }

    /// What the workload `<namespace>/<kind>/<name>` may do: the scopes of its
    /// role in its namespace, while it exists and runs on the cluster whose
    /// key signed its token.
    async fn workload_grant(&self, name: &str, cluster: &str) -> Result<Option<(String, Vec<String>)>, Error> {
        let mut parts = name.splitn(3, '/');
        let (Some(namespace), Some(kind), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
            return Ok(None);
        };
        let kind = match kind {
            "container" => Kind::Containers,
            "deployment" => Kind::Deployments,
            "daemonset" => Kind::DaemonSets,
            "job" => Kind::Jobs,
            _ => return Ok(None),
        };
        let mut workload = self.store.get(kind, namespace, name).await;
        // The Manager reports these Jobs; what they may do is up to the CronJob.
        if let Ok(AnyObject::Jobs(j)) = &workload
            && let Some(cron_job) = j.owner.strip_prefix("cronjob/")
        {
            workload = self.store.get(Kind::CronJobs, namespace, cron_job).await;
        }
        let workload = match workload {
            Err(Error::NotFound) => return Ok(None),
            workload => workload?,
        };
        let (here, spec) = match &workload {
            // Managers report the ones of other workloads.
            AnyObject::Containers(c) => (c.owner.is_empty() && c.status.cluster == cluster, c.spec()),
            AnyObject::Deployments(d) => (d.status.cluster == cluster, d.spec()),
            AnyObject::DaemonSets(d) => {
                let cluster = self.table::<v1::Cluster>().find("", cluster).await?;
                (cluster.is_some_and(|c| matches(&d.placement.cluster_selector, &c.meta.labels)), d.spec())
            }
            AnyObject::Jobs(j) => (j.owner.is_empty() && j.status.cluster == cluster, j.spec()),
            AnyObject::CronJobs(c) => (c.status.cluster == cluster, c.spec()),
            _ => return Ok(None),
        };
        let Some(role) = spec.filter(|spec| here && !spec.role.is_empty()).map(|spec| &spec.role) else {
            return Ok(None);
        };
        let role = self.table::<v1::Role>().find("", role).await?;
        Ok(role.map(|role| (namespace.to_owned(), role.scopes.clone())))
    }

    /// Waits until the caller of a stream loses its credential or its rights
    /// change. Streams end then: they were allowed by what was true at their
    /// start. Called before their other checks, so no change is missed.
    pub(crate) async fn revoked(
        &self,
        ctx: &RequestContext,
    ) -> Result<impl Future<Output = ()> + Send + 'static + use<>, ConnectError> {
        let (hub, caller, mut events) = (self.clone(), caller(ctx)?, self.store.subscribe());
        let access = self.access(&caller).await?;
        Ok(async move {
            let left = caller.expires.map(|at| at.duration_since(SystemTime::now()).unwrap_or_default());
            let changed = async {
                // Without the events nobody knows.
                while let Some(event) = events.recv().await {
                    let relevant = matches!(event.kind, Kind::ApiKeys | Kind::Users | Kind::Roles | Kind::RoleBindings);
                    if relevant && !hub.still_allows(&caller, &access).await.unwrap_or(false) {
                        break;
                    }
                }
            };
            tokio::select! {
                () = changed => {}
                () = tokio::time::sleep(left.unwrap_or_default()), if left.is_some() => {}
            }
        })
    }

    async fn still_allows(&self, caller: &Principal, access: &Access) -> Result<bool, ConnectError> {
        if let Some(key) = &caller.key_hash
            && self.table::<v1::ApiKey>().find("", key).await?.is_none()
        {
            return Ok(false);
        }
        if caller.ty == SubjectType::User
            && caller.scopes.is_none()
            && self.table::<v1::User>().find("", &caller.name).await?.is_none_or(|user| user.disabled)
        {
            return Ok(false);
        }
        Ok(self.access(caller).await? == *access)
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
        if atellar_auth::is_signed(credential) {
            return self.authenticate_workload(credential).await;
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

impl Hub {
    /// Accepts the tokens of users' containers. Those of nodes and system
    /// workloads are only for Managers.
    async fn authenticate_workload(&self, token: &str) -> Result<Principal, atellar_auth::Error> {
        use atellar_auth::Error::Invalid;

        let cluster = atellar_auth::claimed_cluster(token).ok_or(Invalid)?;
        // Every cluster has a key.
        self.table::<v1::Cluster>().get("", &cluster).await.map_err(unknown)?;
        let key = self.cluster_key(&cluster).await.map_err(|e| atellar_auth::Error::Backend(e.into()))?;
        let claims = atellar_auth::verify(&key, token, SystemTime::now())?;
        if claims.ty != SubjectType::Workload as i32 || !claims.name.contains('/') || claims.cluster != cluster {
            return Err(Invalid);
        }
        Ok(Principal {
            ty: SubjectType::Workload,
            name: claims.name,
            cluster,
            scopes: None,
            key_hash: None,
            expires: Some(UNIX_EPOCH + Duration::from_secs(claims.expires.max(0) as u64)),
        })
    }
}

fn unknown(e: Error) -> atellar_auth::Error {
    match e {
        Error::NotFound => atellar_auth::Error::Invalid,
        e => atellar_auth::Error::Backend(e.into()),
    }
}
