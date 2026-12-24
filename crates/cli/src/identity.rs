use std::time::SystemTime;

use anyhow::{Result, bail};
use atellar_api::v1;
use clap::{Args, Subcommand};
use jiff::SignedDuration;

use crate::Env;
use crate::kinds::{self, kind};
use crate::print::{DATE, DATE_TIME, age, enum_name, local, utc, yes_no};
use crate::spec::{self, List, parse_enum};

kind!(User: "users", UserVerb, users {
    list_users, watch_users, get get_user, delete delete_user
}, |u| {
    "NAME": u.meta.name,
    "DISPLAY NAME": u.display_name,
    "DISABLED": yes_no(u.disabled),
    "AGE": age(&u.meta),
});

#[derive(Subcommand)]
pub enum UserVerb {
    /// Create a user; give it API keys and role bindings
    Create {
        name: String,
        /// full name
        #[arg(long)]
        display_name: String,
    },
}

impl kinds::Verb for UserVerb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let UserVerb::Create { name, display_name } = self;
        let user = v1::User { meta: meta(name).into(), display_name, ..Default::default() };
        let req = v1::CreateUserRequest { user: user.into(), ..Default::default() };
        let created = env.hub().await?.users.create_user(req).await?;
        env.print(&[created.into_owned()])
    }
}

kind!(Role: "roles", RoleVerb, roles {
    list_roles, watch_roles, get get_role, delete delete_role
}, |r| {
    "NAME": r.meta.name,
    "BUILTIN": yes_no(r.builtin),
    "SCOPES": r.scopes.join(","),
});

#[derive(Subcommand)]
pub enum RoleVerb {
    /// Create a role from scopes
    Create {
        name: String,
        /// scopes the role grants
        #[arg(long, value_parser = spec::list)]
        scope: Vec<List>,
    },
}

impl kinds::Verb for RoleVerb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let RoleVerb::Create { name, scope } = self;
        let role = v1::Role { meta: meta(name).into(), scopes: scope.concat(), ..Default::default() };
        let req = v1::CreateRoleRequest { role: role.into(), ..Default::default() };
        let created = env.hub().await?.roles.create_role(req).await?;
        env.print(&[created.into_owned()])
    }
}

kind!(RoleBinding: "role-bindings", RoleBindingVerb, role_bindings {
    list_role_bindings, watch_role_bindings, get get_role_binding,
    delete delete_role_binding
}, |b| {
    "NAME": b.meta.name,
    "SUBJECT": format!("{}/{}", enum_name(b.subject_type), b.subject),
    "ROLE": b.role,
    "NAMESPACE": if b.scope_namespace.is_empty() { "*" } else { &b.scope_namespace },
});

#[derive(Subcommand)]
pub enum RoleBindingVerb {
    /// Grant a role to a user or automation
    Create {
        name: String,
        /// user to bind
        #[arg(long)]
        user: String,
        /// automation to bind
        #[arg(long)]
        automation: String,
        /// role to grant
        #[arg(long)]
        role: String,
        /// limit the grant to one namespace (default: all)
        #[arg(long)]
        scope_namespace: String,
    },
}

impl kinds::Verb for RoleBindingVerb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let RoleBindingVerb::Create { name, user, automation, role, scope_namespace } = self;
        let (subject_type, subject) = subject(user, automation)?;
        let binding = v1::RoleBinding {
            meta: meta(name).into(),
            subject_type: subject_type.into(),
            subject,
            role,
            scope_namespace,
            ..Default::default()
        };
        let req = v1::CreateRoleBindingRequest { role_binding: binding.into(), ..Default::default() };
        let created = env.hub().await?.role_bindings.create_role_binding(req).await?;
        env.print(&[created.into_owned()])
    }
}

kind!(ApiKey: "api-keys", ApiKeyVerb, api_keys {
    list_api_keys, watch_api_keys, get get_api_key, delete delete_api_key
}, |k| {
    "NAME": k.meta.name,
    "SUBJECT": format!("{}/{}", enum_name(k.subject_type), k.subject),
    "EXPIRES": utc(&k.expire_time, DATE),
});

#[derive(Subcommand)]
pub enum ApiKeyVerb {
    /// Create an API key for a user or an automation (shown once)
    Create {
        /// user the key belongs to
        #[arg(long)]
        user: String,
        /// automation name the key belongs to
        #[arg(long)]
        automation: String,
    },
}

impl kinds::Verb for ApiKeyVerb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let ApiKeyVerb::Create { user, automation } = self;
        let (subject_type, subject) = subject(user, automation)?;
        let key = v1::ApiKey { subject_type: subject_type.into(), subject, ..Default::default() };
        let req = v1::CreateApiKeyRequest { api_key: key.into(), ..Default::default() };
        let created = env.hub().await?.api_keys.create_api_key(req).await?.into_owned();
        Ok(writeln!(env.out, "{}", created.secret)?)
    }
}

kind!(JoinToken: "join-tokens", JoinTokenVerb, join_tokens {
    list_join_tokens, watch_join_tokens, get get_join_token, delete delete_join_token
}, |t| {
    "NAME": t.meta.name,
    "KIND": enum_name(t.kind),
    "CLUSTER": t.cluster,
    "USES": if t.max_uses > 0 { format!("{}/{}", t.uses, t.max_uses) } else { t.uses.to_string() },
    "EXPIRES": local(&t.expire_time, DATE_TIME),
});

#[derive(Subcommand)]
pub enum JoinTokenVerb {
    Create(CreateJoinToken),
}

/// Create a token that admits a node or a cluster's Manager (shown once)
#[derive(Args)]
pub struct CreateJoinToken {
    /// node or manager
    #[arg(long, default_value = "node", value_parser = parse_enum::<v1::JoinTokenKind>)]
    kind: v1::JoinTokenKind,
    /// cluster the node or Manager joins
    #[arg(long)]
    cluster: String,
    /// validity
    #[arg(long, default_value = "24h")]
    ttl: SignedDuration,
    /// uses before the token expires (0 = unlimited)
    #[arg(long, default_value_t = 0)]
    max_uses: i32,
}

impl kinds::Verb for JoinTokenVerb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let JoinTokenVerb::Create(CreateJoinToken { kind, cluster, ttl, max_uses }) = self;
        let expire_time = SystemTime::try_from(jiff::Timestamp::now().checked_add(ttl)?)?;
        let token = v1::JoinToken {
            kind: kind.into(),
            cluster,
            max_uses,
            expire_time: atellar_api::timestamp(expire_time).into(),
            ..Default::default()
        };
        let req = v1::CreateJoinTokenRequest { join_token: token.into(), ..Default::default() };
        let created = env.hub().await?.join_tokens.create_join_token(req).await?.into_owned();
        let join = match kind {
            v1::JoinTokenKind::Manager => "atellar manager join --hub <hub:7440>",
            _ => "atellar agent join --manager <manager:7441>",
        };
        Ok(writeln!(env.out, "{join} --token {} --ca-cert-hash {}", created.secret, created.ca_cert_hash)?)
    }
}

pub async fn whoami(env: &mut Env<'_>) -> Result<()> {
    let who = env.hub().await?.api_keys.who_am_i(v1::WhoAmIRequest::default()).await?.into_owned();
    writeln!(env.out, "{}/{}", enum_name(who.subject_type), who.subject)?;
    Ok(writeln!(env.out, "scopes: {}", who.scopes.join(", "))?)
}

fn meta(name: String) -> v1::Meta {
    v1::Meta { name, ..Default::default() }
}

/// The one of `--user` and `--automation` that was given.
fn subject(user: String, automation: String) -> Result<(v1::SubjectType, String)> {
    match (user.is_empty(), automation.is_empty()) {
        (false, true) => Ok((v1::SubjectType::User, user)),
        (true, false) => Ok((v1::SubjectType::Automation, automation)),
        _ => bail!("give exactly one of --user and --automation"),
    }
}
