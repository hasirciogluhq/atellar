//! The Hub from the outside: every scenario runs on each store.

mod access_grants;
mod custom_kinds;
mod public_ports;

use std::panic::{AssertUnwindSafe, resume_unwind};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use atellar_api::v1::{self, EventType, JoinTokenKind, NetworkType, SubjectType};
use atellar_api::{ResourceKind, resource};
use atellar_auth::{Bearer, Credential, SYSTEM_NAMESPACE};
use atellar_client::Client;
use atellar_pki::{Identity, Transport, certificate_request};
use atellar_store::{Kind, Memory, Object, Postgres, Store, Table, new_id};
use atellar_stream::{Mirror, object_key};
use connectrpc::{ConnectError, ErrorCode};
use futures::FutureExt;
use sqlx::{AssertSqlSafe, Connection, PgConnection, raw_sql};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::{Instant, sleep, timeout};
use v1::__buffa::oneof::{hub_update, manager_message};

use access_grants::access_grants;
use custom_kinds::{
    custom_objects, objects_become_resources_fast, roles_never_give_more_rights, templates, versions, workload_identity,
};
use public_ports::public_ports;

use crate::Config;
use crate::testing::{ADMIN_TOKEN, TestHub, config};

/// The database of one test as two Hubs open it.
type Stores = [Arc<dyn Store>; 2];

macro_rules! on_every_store {
    ($($scenario:ident),* $(,)?) => {
        mod memory {
            use super::*;
            $(#[tokio::test]
            async fn $scenario() {
                let store: Arc<dyn Store> = Arc::new(Memory::default());
                super::$scenario([store.clone(), store]).await;
            })*
        }

        mod postgres {
            $(#[tokio::test]
            async fn $scenario() {
                super::with_postgres(super::$scenario).await;
            })*
        }
    };
}

on_every_store!(
    namespaces,
    access_grants,
    public_ports,
    authorization,
    no_escalation,
    revoked_watches,
    ingress_hosts,
    join_flow,
    secrets_are_sealed,
    deployment_rollback,
    replicas,
    seed,
    blocks,
    certificates,
    ingresses,
    key_rotation,
    manager_state,
    changes_are_fast,
    slow_log_readers,
    watches,
    one_ca,
    only_one_name_wins,
    custom_objects,
    templates,
    objects_become_resources_fast,
    versions,
    roles_never_give_more_rights,
    workload_identity,
);

/// Runs a scenario in its own schema, dropped afterwards. Skips it without a
/// test database.
async fn with_postgres(scenario: impl AsyncFnOnce(Stores)) {
    let Ok(base) = std::env::var("ATELLAR_TEST_DATABASE_URL") else {
        eprintln!("skipped: ATELLAR_TEST_DATABASE_URL not set");
        return;
    };
    let schema = new_id("hubtest");
    let mut admin = PgConnection::connect(&base).await.unwrap();
    raw_sql(AssertSqlSafe(format!("CREATE SCHEMA {schema}"))).execute(&mut admin).await.unwrap();
    let url = format!("{base}{}search_path={schema}", if base.contains('?') { '&' } else { '?' });
    let open = async || Arc::new(Postgres::open(&url).await.unwrap()) as Arc<dyn Store>;
    let result = AssertUnwindSafe(scenario([open().await, open().await])).catch_unwind().await;
    // The last writes of a Hub that is stopping may deadlock with it.
    let drop_schema = format!("DROP SCHEMA {schema} CASCADE");
    until("drop the schema", async || raw_sql(AssertSqlSafe(drop_schema.clone())).execute(&mut admin).await.is_ok())
        .await;
    if let Err(e) = result {
        resume_unwind(e);
    }
}

type HubClient = v1::HubServiceClient<Bearer<Transport>>;

impl TestHub {
    fn client(&self, credential: &str) -> Client {
        Client::new(&self.addr.to_string(), credential, self.hub.ca_pem()).unwrap()
    }

    fn admin(&self) -> Client {
        self.client(ADMIN_TOKEN)
    }

    /// The client of the service for Managers.
    fn internal(&self, credential: &str) -> HubClient {
        let (transport, config) = atellar_pki::connect(self.hub.ca_pem(), &self.addr.to_string(), None).unwrap();
        v1::HubServiceClient::new(Bearer::new(transport, Credential::new(credential)), config)
    }

    /// Creates a user with one role and returns their API key.
    async fn user(&self, user: &str, role: &str, namespace: &str) -> String {
        let admin = self.admin();
        let request = v1::User { meta: named(user).into(), ..Default::default() };
        let request = v1::CreateUserRequest { user: request.into(), ..Default::default() };
        admin.users.create_user(request).await.unwrap();
        let binding = v1::RoleBinding {
            meta: named(&format!("{user}-{role}")).into(),
            subject_type: SubjectType::User.into(),
            subject: user.into(),
            role: role.into(),
            scope_namespace: namespace.into(),
            ..Default::default()
        };
        let request = v1::CreateRoleBindingRequest { role_binding: binding.into(), ..Default::default() };
        admin.role_bindings.create_role_binding(request).await.unwrap();
        let key = v1::ApiKey { subject_type: SubjectType::User.into(), subject: user.into(), ..Default::default() };
        let request = v1::CreateApiKeyRequest { api_key: key.into(), ..Default::default() };
        admin.api_keys.create_api_key(request).await.unwrap().into_owned().secret
    }

    async fn join_token(&self, kind: JoinTokenKind, cluster: &str, max_uses: i32) -> v1::CreateJoinTokenResponse {
        let token = v1::JoinToken { kind: kind.into(), cluster: cluster.into(), max_uses, ..Default::default() };
        let request = v1::CreateJoinTokenRequest { join_token: token.into(), ..Default::default() };
        self.admin().join_tokens.create_join_token(request).await.unwrap().into_owned()
    }

    async fn join_manager(&self, cluster: &str) -> v1::RegisterManagerResponse {
        let token = self.join_token(JoinTokenKind::Manager, cluster, 1).await.secret;
        let request = v1::RegisterManagerRequest { token, csr_pem: csr(), ..Default::default() };
        self.internal("").register_manager(request).await.unwrap().into_owned()
    }

    fn table<T: Object>(&self) -> Table<T> {
        Table::new(self.store.clone())
    }
}

/// The far end of a Manager stream. It ends when dropped.
struct FakeManager {
    out: UnboundedSender<v1::ManagerMessage>,
    updates: UnboundedReceiver<v1::HubUpdate>,
    state: Mirror,
}

impl FakeManager {
    async fn connect(client: HubClient) -> Self {
        let (out, mut messages) = mpsc::unbounded_channel();
        let (received, updates) = mpsc::unbounded_channel();
        let (mut send, mut receive) = client.sync().await.unwrap().into_split();
        tokio::spawn(async move {
            while let Some(message) = messages.recv().await {
                if send.send(message).await.is_err() {
                    return;
                }
            }
            send.close_send();
        });
        tokio::spawn(async move {
            while let Ok(Some(update)) = receive.message().await {
                if received.send(update.to_owned_message()).is_err() {
                    return;
                }
            }
        });
        let manager = Self { out, updates, state: Mirror::default() };
        manager.send(v1::ClusterReport { version: "test".into(), ..Default::default() });
        manager
    }

    fn send(&self, msg: impl Into<manager_message::Msg>) {
        self.out.send(v1::ManagerMessage { msg: Some(msg.into()), ..Default::default() }).unwrap();
    }

    /// Reports a complete state.
    fn send_state(&self, objects: impl IntoIterator<Item = v1::Change>) {
        let synced = v1::Change { synced: true, ..Default::default() };
        let changes = objects.into_iter().chain([synced]).collect();
        self.send(v1::Changes { changes, ..Default::default() });
    }

    /// The next message that is not part of the feed.
    async fn next(&mut self) -> hub_update::Msg {
        loop {
            let update = timeout(Duration::from_secs(5), self.updates.recv()).await.expect("no update").unwrap();
            match update.msg {
                Some(hub_update::Msg::Changes(changes)) => drop(self.state.apply(*changes)),
                msg => return msg.unwrap(),
            }
        }
    }

    /// Follows the feed until `done`.
    async fn until(&mut self, what: &str, done: impl Fn(&Mirror) -> bool) {
        while !done(&self.state) {
            let update = timeout(Duration::from_secs(5), self.updates.recv()).await;
            if let Some(hub_update::Msg::Changes(changes)) = update.expect(what).expect(what).msg {
                self.state.apply(*changes);
            }
        }
    }
}

async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done().await {
        assert!(Instant::now() < deadline, "timed out: {what}");
        sleep(Duration::from_millis(10)).await;
    }
}

fn code<T>(result: Result<T, ConnectError>) -> Option<ErrorCode> {
    result.err().map(|e| e.code)
}

fn csr() -> String {
    certificate_request().unwrap().csr_pem
}

fn named(name: &str) -> v1::Meta {
    v1::Meta { name: name.into(), ..Default::default() }
}

fn system(name: &str) -> v1::Meta {
    v1::Meta { namespace: SYSTEM_NAMESPACE.into(), ..named(name) }
}

fn get(namespace: &str, name: &str) -> v1::GetRequest {
    v1::GetRequest { namespace: namespace.into(), name: name.into(), ..Default::default() }
}

fn delete(namespace: &str, name: &str) -> v1::DeleteRequest {
    v1::DeleteRequest { namespace: namespace.into(), name: name.into(), ..Default::default() }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|&v| v.into()).collect()
}

async fn create_namespace(client: &Client, namespace: v1::Namespace) -> Result<v1::Namespace, ConnectError> {
    let request = v1::CreateNamespaceRequest { namespace: namespace.into(), ..Default::default() };
    Ok(client.namespaces.create_namespace(request).await?.into_owned())
}

fn private(name: &str, cidrs: &[&str]) -> v1::Namespace {
    v1::Namespace {
        meta: named(name).into(),
        network_type: NetworkType::Private.into(),
        cidrs: strings(cidrs),
        service_cidrs: strings(&["10.13.0.0/24", "fd13::/112"]),
        ..Default::default()
    }
}

async fn namespaces([store, _]: Stores) {
    let hub = TestHub::start_on(store).await;
    let client = hub.admin();
    let default = |name: &str| v1::Namespace { meta: named(name).into(), ..Default::default() };
    let mut ids = std::collections::HashSet::new();
    for (name, namespace, want) in [
        ("default", default("team-a"), None),
        ("private", private("cust-1", &["10.12.0.0/16", "fd12::/48"]), None),
        ("private overlapping", private("cust-2", &["10.12.0.0/16", "fd12::/48"]), None),
        ("private without v6", private("cust-3", &["10.12.0.0/16"]), Some(ErrorCode::InvalidArgument)),
        (
            "default with cidrs",
            v1::Namespace { cidrs: strings(&["10.0.0.0/8"]), ..default("bad") },
            Some(ErrorCode::InvalidArgument),
        ),
        ("bad name", default("Bad_Name"), Some(ErrorCode::InvalidArgument)),
        ("duplicate", default("team-a"), Some(ErrorCode::AlreadyExists)),
    ] {
        let created = create_namespace(&client, namespace).await;
        if let Ok(namespace) = &created {
            assert!(namespace.namespace_id != 0 && ids.insert(namespace.namespace_id), "{name}: ID reused");
        }
        assert_eq!(code(created), want, "{name}");
    }

    let retry = v1::CreateNamespaceRequest {
        namespace: default("retry").into(),
        request_id: "req-1".into(),
        ..Default::default()
    };
    let first = client.namespaces.create_namespace(retry.clone()).await.unwrap().into_owned();
    let again = client.namespaces.create_namespace(retry).await.unwrap().into_owned();
    assert_eq!(first.meta.id, again.meta.id, "a retry returns the first result");
    let other = hub.client(&hub.user("other", "admin", "").await);
    let request = v1::CreateNamespaceRequest {
        namespace: default("others").into(),
        request_id: "req-1".into(),
        ..Default::default()
    };
    let created = other.namespaces.create_namespace(request).await.unwrap().into_owned();
    assert_eq!(created.meta.name, "others", "the same ID of another caller is another request");

    let stored = client.namespaces.get_namespace(get("", "cust-1")).await.unwrap().into_owned();
    let update = async |namespace: v1::Namespace| code(client.namespaces.update_namespace(namespace).await);
    let changed_type = v1::Namespace { network_type: NetworkType::Default.into(), ..stored.clone() };
    assert_eq!(update(changed_type).await, Some(ErrorCode::InvalidArgument));
    let egress = v1::Namespace { internet_egress: true, ..stored };
    assert_eq!(update(egress.clone()).await, None);
    assert_eq!(update(egress.clone()).await, Some(ErrorCode::Aborted), "a stale update");
    let mut unversioned = egress;
    unversioned.meta.get_or_insert_default().resource_version = 0;
    let updates = futures::future::join_all((0..8).map(|_| update(unversioned.clone()))).await;
    assert_eq!(updates, [None; 8], "updates without a version at the same time");
    let deleted = client.namespaces.delete_namespace(delete("", SYSTEM_NAMESPACE)).await;
    assert_eq!(code(deleted), Some(ErrorCode::FailedPrecondition));
    let anonymous = hub.client("").namespaces.list_namespaces(v1::ListRequest::default()).await;
    assert_eq!(code(anonymous), Some(ErrorCode::Unauthenticated));
}

async fn authorization([store, _]: Stores) {
    let hub = TestHub::start_on(store).await;
    let admin = hub.admin();
    let secret = hub.user("viv", "viewer", "").await;
    let viewer = hub.client(&secret);

    viewer.namespaces.list_namespaces(v1::ListRequest::default()).await.unwrap();
    let namespace = v1::Namespace { meta: named("x").into(), ..Default::default() };
    assert_eq!(code(create_namespace(&viewer, namespace).await), Some(ErrorCode::PermissionDenied));
    let secrets = v1::ListRequest { namespace: SYSTEM_NAMESPACE.into(), ..Default::default() };
    assert_eq!(code(viewer.secrets.list_secrets(secrets).await), Some(ErrorCode::PermissionDenied));
    let who = viewer.api_keys.who_am_i(v1::WhoAmIRequest::default()).await.unwrap();
    assert_eq!(who.into_owned().subject, "viv");
    let renewed = viewer.api_keys.renew_api_key(v1::RenewApiKeyRequest::default()).await.unwrap().into_owned().secret;
    assert_ne!(renewed, secret);
    admin.users.delete_user(delete("", "viv")).await.unwrap();
    let revoked = hub.client(&renewed).namespaces.list_namespaces(v1::ListRequest::default()).await;
    assert_eq!(code(revoked), Some(ErrorCode::Unauthenticated), "the key of a deleted user");

    let request = v1::ListAuditRequest { subject: "viv".into(), ..Default::default() };
    let audit = admin.audit.list_audit(request).await.unwrap().into_owned();
    let oldest = audit.items.last().unwrap();
    assert_eq!((oldest.result.as_str(), oldest.name.as_str()), ("permission_denied", "x"));
    assert_eq!(oldest.action, "/atellar.v1.NamespaceService/CreateNamespace");

    // A role in one namespace gives nothing on cluster-wide kinds, whatever
    // namespace the caller puts into them.
    let limited = hub.client(&hub.user("nia", "admin", SYSTEM_NAMESPACE).await);
    let role = v1::Role { meta: system("mine").into(), scopes: strings(&["*:write"]), ..Default::default() };
    let request = v1::CreateRoleRequest { role: role.into(), ..Default::default() };
    assert_eq!(code(limited.roles.create_role(request).await), Some(ErrorCode::PermissionDenied));
    let mine = v1::ListRequest { namespace: SYSTEM_NAMESPACE.into(), ..Default::default() };
    limited.configs.list_configs(mine).await.unwrap();
}

/// Whoever manages roles, bindings or keys can hand out only what they have.
async fn no_escalation([store, _]: Stores) {
    let hub = TestHub::start_on(store).await;
    let admin = hub.admin();
    let role = |name: &str, scopes: &[&str]| {
        let role = v1::Role { meta: named(name).into(), scopes: strings(scopes), ..Default::default() };
        v1::CreateRoleRequest { role: role.into(), ..Default::default() }
    };
    let own = ["read", "roles:write", "role_bindings:write", "api_keys:write", "users:write"];
    admin.roles.create_role(role("people", &own)).await.unwrap();
    let hr = hub.client(&hub.user("harriet", "people", "").await);
    hub.user("boss", "admin", "").await;

    let binding = |name: &str, subject: &str, role: &str| {
        let binding = v1::RoleBinding {
            meta: named(name).into(),
            subject_type: SubjectType::User.into(),
            subject: subject.into(),
            role: role.into(),
            ..Default::default()
        };
        v1::CreateRoleBindingRequest { role_binding: binding.into(), ..Default::default() }
    };
    let key = |subject: &str| {
        let key = v1::ApiKey { subject_type: SubjectType::User.into(), subject: subject.into(), ..Default::default() };
        v1::CreateApiKeyRequest { api_key: key.into(), ..Default::default() }
    };
    let denied = Some(ErrorCode::PermissionDenied);
    assert_eq!(code(hr.role_bindings.create_role_binding(binding("up", "harriet", "admin")).await), denied);
    assert_eq!(code(hr.roles.create_role(role("mine", &["secrets:read"])).await), denied);
    let mut people = admin.roles.get_role(get("", "people")).await.unwrap().into_owned();
    people.scopes.push("admin".into());
    assert_eq!(code(hr.roles.update_role(people).await), denied);
    assert_eq!(code(hr.api_keys.create_api_key(key("boss")).await), denied);

    // What they have themselves is fine.
    let request = v1::User { meta: named("newbie").into(), ..Default::default() };
    let request = v1::CreateUserRequest { user: request.into(), ..Default::default() };
    hr.users.create_user(request.clone()).await.unwrap();
    hr.roles.create_role(role("readers", &["read"])).await.unwrap();
    hr.role_bindings.create_role_binding(binding("newbie", "newbie", "viewer")).await.unwrap();
    hr.api_keys.create_api_key(key("newbie")).await.unwrap();

    // Another user of the same name starts without rights.
    hr.users.delete_user(delete("", "newbie")).await.unwrap();
    hr.users.create_user(request).await.unwrap();
    let secret = hr.api_keys.create_api_key(key("newbie")).await.unwrap().into_owned().secret;
    assert_eq!(code(hub.client(&secret).nodes.list_nodes(v1::ListRequest::default()).await), denied);
}

/// An open watch ends when its caller loses the key or the rights for it.
async fn revoked_watches([store, _]: Stores) {
    let hub = TestHub::start_on(store).await;
    let admin = hub.admin();
    for (user, what) in [("a", "key"), ("b", "binding"), ("c", "user"), ("d", "disabled")] {
        let secret = hub.user(user, "viewer", "").await;
        let mut watch = hub.client(&secret).namespaces.watch_namespaces(v1::WatchRequest::default()).await.unwrap();
        assert!(watch.message().await.unwrap().is_some());
        // Of somebody else.
        hub.user(&format!("{user}-2"), "viewer", "").await;
        assert!(
            timeout(Duration::from_millis(200), async { while watch.message().await.unwrap().is_some() {} })
                .await
                .is_err()
        );
        match what {
            "key" => drop(admin.api_keys.delete_api_key(delete("", &atellar_auth::hash(&secret))).await.unwrap()),
            "binding" => {
                drop(admin.role_bindings.delete_role_binding(delete("", &format!("{user}-viewer"))).await.unwrap());
            }
            "user" => drop(admin.users.delete_user(delete("", user)).await.unwrap()),
            _ => {
                let mut user = admin.users.get_user(get("", user)).await.unwrap().into_owned();
                user.disabled = true;
                admin.users.update_user(user).await.unwrap();
            }
        }
        let ended = timeout(Duration::from_secs(5), async { while watch.message().await.unwrap().is_some() {} });
        assert!(ended.await.is_ok(), "{what}");
    }
}

/// A host belongs to one namespace unless the caller may change both.
async fn ingress_hosts([store, _]: Stores) {
    let hub = TestHub::start_on(store).await;
    let admin = hub.admin();
    for name in ["shop", "evil"] {
        let namespace = v1::Namespace { meta: named(name).into(), ..Default::default() };
        create_namespace(&admin, namespace).await.unwrap();
    }
    let evil = hub.client(&hub.user("eve", "deployer", "evil").await);
    let ingress = |namespace: &str, name: &str, host: &str, path: &str| {
        let ingress = v1::Ingress {
            meta: v1::Meta { namespace: namespace.into(), name: name.into(), ..Default::default() }.into(),
            host: host.into(),
            // Wildcards have no automatic certificate.
            path: if host.starts_with('*') { String::new() } else { path.into() },
            tls_passthrough: host.starts_with('*'),
            service: "web".into(),
            service_port: 80,
            ..Default::default()
        };
        v1::CreateIngressRequest { ingress: ingress.into(), ..Default::default() }
    };
    for (name, host) in [("exact", "shop.com"), ("wildcard", "*.shop.com")] {
        admin.ingresses.create_ingress(ingress("shop", name, host, "/")).await.unwrap();
    }
    for (name, host, allowed) in [
        ("path", "shop.com", false),
        ("specific", "login.shop.com", false),
        ("deeper", "a.b.shop.com", true),
        ("other", "evil.com", true),
    ] {
        let created = evil.ingresses.create_ingress(ingress("evil", name, host, "/login")).await;
        assert_eq!(code(created), (!allowed).then_some(ErrorCode::PermissionDenied), "{name}");
    }
    let mut other = evil.ingresses.get_ingress(get("evil", "other")).await.unwrap().into_owned();
    other.host = "shop.com".into();
    assert_eq!(code(evil.ingresses.update_ingress(other).await), Some(ErrorCode::PermissionDenied));
    admin.ingresses.create_ingress(ingress("evil", "shared", "shop.com", "/evil")).await.unwrap();
}

async fn join_flow([store, _]: Stores) {
    let hub = TestHub::start_on(store).await;
    let token = hub.join_token(JoinTokenKind::Manager, "eu", 1).await;
    assert_eq!(token.ca_cert_hash, hub.hub.ca.hash().to_string());
    let request = v1::RegisterManagerRequest { token: token.secret, csr_pem: csr(), ..Default::default() };
    let anonymous = hub.internal("");
    let large = v1::RegisterManagerRequest { token: "x".repeat(1 << 20), ..request.clone() };
    let refused = anonymous.register_manager(large).await;
    assert_eq!(code(refused), Some(ErrorCode::ResourceExhausted), "strangers cannot fill the memory");
    let registered = anonymous.register_manager(request.clone()).await.unwrap().into_owned();
    let reused = anonymous.register_manager(request).await;
    assert_eq!(code(reused), Some(ErrorCode::PermissionDenied), "a single-use token");

    let manager = hub.internal(&registered.api_key);
    let token = hub.join_token(JoinTokenKind::Node, "eu", 0).await.secret;
    let request = v1::RegisterNodeRequest {
        token,
        name: "n1".into(),
        csr_pem: csr(),
        wireguard_public_key: "pub".into(),
        ..Default::default()
    };
    let node = manager.register_node(request.clone()).await.unwrap().into_owned();
    let claims = atellar_auth::verify(&registered.cluster_key, &node.api_key, SystemTime::now()).unwrap();
    assert_eq!((claims.name.as_str(), claims.cluster.as_str()), ("n1", "eu"));
    assert_eq!(node.backbone_ip, "100.64.0.1");
    assert_eq!(code(manager.register_node(request).await), Some(ErrorCode::AlreadyExists));
    let us = hub.internal(&hub.join_manager("us").await.api_key);
    let token = hub.join_token(JoinTokenKind::Node, "us", 0).await.secret;
    let request = v1::RegisterNodeRequest { token, name: "n2".into(), csr_pem: csr(), ..Default::default() };
    let err = manager.register_node(request).await.err().unwrap();
    assert_eq!(err.message.as_deref(), Some(r#"token is for cluster "us", not "eu""#));
    let at_hub = hub.client(&node.api_key).namespaces.list_namespaces(v1::ListRequest::default()).await;
    assert_eq!(code(at_hub), Some(ErrorCode::Unauthenticated), "node tokens are for Managers");

    let renew = v1::RenewNodeRequest { node: "n1".into(), csr_pem: csr(), ..Default::default() };
    let renewed = manager.renew_node(renew.clone()).await.unwrap().into_owned();
    assert!(atellar_auth::verify(&registered.cluster_key, &renewed.api_key, SystemTime::now()).is_ok());
    let stolen = us.renew_node(renew).await;
    assert_eq!(code(stolen), Some(ErrorCode::PermissionDenied));

    for (workload, want) in [("", None), ("dns", None), ("nope", Some(ErrorCode::InvalidArgument))] {
        let request = v1::IssueCertificateRequest { workload: workload.into(), csr_pem: csr(), ..Default::default() };
        assert_eq!(code(manager.issue_certificate(request).await), want, "{workload}");
    }
    let block = v1::AllocateBlockRequest { namespace_id: 1, family: 4, ..Default::default() };
    let as_admin = hub.internal(ADMIN_TOKEN).allocate_block(block).await;
    assert_eq!(code(as_admin), Some(ErrorCode::PermissionDenied), "an admin calling a Manager method");
}

async fn blocks([store, _]: Stores) {
    let hub = TestHub::start_on(store).await;
    let admin = hub.admin();
    let manager = hub.internal(&hub.join_manager("eu").await.api_key);
    let allocate = async |namespace_id: u32, family: i32| {
        let request = v1::AllocateBlockRequest { namespace_id, family, ..Default::default() };
        manager.allocate_block(request).await.map(|block| block.into_owned().cidr)
    };
    let web = v1::Namespace { meta: named("web").into(), ..Default::default() };
    let web = create_namespace(&admin, web).await.unwrap().namespace_id;
    assert_eq!(allocate(web, 4).await.unwrap(), "10.128.0.0/26");
    assert_eq!(allocate(web, 4).await.unwrap(), "10.128.0.64/26");
    assert_eq!(allocate(web, 6).await.unwrap(), "fd00:a7e1:1::/120");
    // Overlapping private networks get the same blocks.
    for name in ["cust-1", "cust-2"] {
        let id = create_namespace(&admin, private(name, &["10.12.0.0/25", "fd12::/48"])).await.unwrap().namespace_id;
        assert_eq!(allocate(id, 4).await.unwrap(), "10.12.0.0/26", "{name}");
        assert_eq!(allocate(id, 4).await.unwrap(), "10.12.0.64/26", "{name}");
        assert_eq!(code(allocate(id, 4).await), Some(ErrorCode::ResourceExhausted), "{name}");
    }
    assert_eq!(code(allocate(99, 4).await), Some(ErrorCode::NotFound));
    assert_eq!(code(allocate(web, 5).await), Some(ErrorCode::InvalidArgument));
    // Allocations at the same time never get the same block.
    let at_once = futures::future::join_all((0..8).map(|_| allocate(web, 4))).await;
    let distinct: std::collections::HashSet<_> = at_once.into_iter().map(Result::unwrap).collect();
    assert_eq!(distinct.len(), 8);
}

fn secret(value: &str) -> v1::CreateSecretRequest {
    let data = [("password".to_owned(), value.as_bytes().to_vec())].into_iter().collect();
    let secret = v1::Secret { meta: system("db").into(), data, ..Default::default() };
    v1::CreateSecretRequest { secret: secret.into(), ..Default::default() }
}

async fn secrets_are_sealed([store, _]: Stores) {
    let hub = TestHub::start_on(store).await;
    let client = hub.admin().secrets;
    client.create_secret(secret("hunter2")).await.unwrap();
    let stored = hub.table::<v1::Secret>().get(SYSTEM_NAMESPACE, "db").await.unwrap();
    assert!(!stored.data["password"].windows(7).any(|w| w == b"hunter2"), "stored in plain text");
    let shown = client.get_secret(get(SYSTEM_NAMESPACE, "db")).await.unwrap().into_owned();
    assert_eq!(shown.data["password"], b"hunter2");
}

async fn key_rotation([store, _]: Stores) {
    let (old, new) = (vec![1; 32], vec![2; 32]);
    let with = |secret_keys: Vec<Vec<u8>>| Config { secret_keys, ..config() };
    let hub = TestHub::start_with(with(vec![old.clone()]), store.clone()).await;
    let ca = hub.hub.ca_pem().to_owned();
    hub.admin().secrets.create_secret(secret("hunter2")).await.unwrap();
    let cluster_key = hub.join_manager("eu").await.cluster_key;
    drop(hub);
    drop(TestHub::start_with(with(vec![new.clone(), old]), store.clone()).await);

    let hub = TestHub::start_with(with(vec![new]), store).await;
    assert_eq!(hub.hub.ca_pem(), ca);
    let shown = hub.admin().secrets.get_secret(get(SYSTEM_NAMESPACE, "db")).await.unwrap().into_owned();
    assert_eq!(shown.data["password"], b"hunter2");
    assert_eq!(hub.join_manager("eu").await.cluster_key, cluster_key);
}

async fn deployment_rollback([store, _]: Stores) {
    let hub = TestHub::start_on(store).await;
    let status = v1::ClusterStatus { connected: true, ..Default::default() }.into();
    let cluster = v1::Cluster { meta: named("eu").into(), status, ..Default::default() };
    hub.table().create(cluster, "").await.unwrap();
    let client = hub.admin().deployments;
    let template = |image: &str| v1::Template {
        labels: [("app".to_owned(), "web".to_owned())].into_iter().collect(),
        spec: v1::ContainerSpec { image: image.into(), ..Default::default() }.into(),
        ..Default::default()
    };
    let deployment = v1::Deployment {
        meta: system("web").into(),
        template: template("nginx:1").into(),
        replicas: 2,
        ..Default::default()
    };
    let request = v1::CreateDeploymentRequest { deployment: deployment.into(), ..Default::default() };
    let created = client.create_deployment(request).await.unwrap().into_owned();
    assert_eq!((created.status.cluster.as_str(), created.max_surge, created.history.len()), ("eu", 1, 1));
    let next = v1::Deployment { template: template("nginx:2").into(), ..created };
    let updated = client.update_deployment(next).await.unwrap().into_owned();
    assert_eq!(updated.status.revision, 2);
    let to = |revision| v1::RollbackDeploymentRequest {
        namespace: SYSTEM_NAMESPACE.into(),
        name: "web".into(),
        revision,
        ..Default::default()
    };
    let back = client.rollback_deployment(to(0)).await.unwrap().into_owned();
    assert_eq!(back.template.spec.image, "nginx:1");
    assert_eq!((back.status.revision, back.history.len()), (3, 3));
    assert_eq!(code(client.rollback_deployment(to(42)).await), Some(ErrorCode::NotFound));
}

fn put<T: Object + Into<ResourceKind>>(object: T) -> v1::Change {
    v1::Change { key: object_key(T::KIND.table(), object.meta()), put: resource(object).into(), ..Default::default() }
}

/// A container as a Manager reports it.
fn container(name: &str, cluster: &str) -> v1::Container {
    v1::Container {
        meta: system(name).into(),
        owner: "deployment/api".into(),
        spec: v1::ContainerSpec { image: "nginx".into(), ..Default::default() }.into(),
        status: v1::ContainerStatus { cluster: cluster.into(), ..Default::default() }.into(),
        ..Default::default()
    }
}

/// Two Hubs on one store with a Manager streaming to the first: logs, Manager
/// messages and flows reach it through the second.
async fn replicas([a, b]: Stores) {
    let (a, b) = (TestHub::start_on(a).await, TestHub::start_on(b).await);
    let api_key = a.join_manager("eu").await.api_key;
    a.table().create(container("api-1", "eu"), "").await.unwrap();
    let mut manager = FakeManager::connect(a.internal(&api_key)).await;
    let first = a.addr.to_string();
    until("the first Hub holds eu", async || b.hub.holder("eu").await.as_ref() == Some(&first)).await;
    manager.until("the first snapshot", Mirror::synced).await;

    let request = v1::LogsRequest { namespace: SYSTEM_NAMESPACE.into(), name: "api-1".into(), ..Default::default() };
    let client = b.admin();
    let answer = async {
        let hub_update::Msg::Log(log) = manager.next().await else { panic!("not a log request") };
        let line = v1::LogLine { text: "hello".into(), ..Default::default() };
        manager.send(v1::LogData { id: log.id, lines: vec![line], done: true, ..Default::default() });
    };
    let read = async {
        let mut logs = client.containers.logs(request.clone()).await.unwrap();
        let line = logs.message().await.unwrap().unwrap().to_owned_message();
        assert_eq!(line.text, "hello");
        assert!(logs.message().await.unwrap().is_none(), "the log ends");
    };
    tokio::join!(answer, read);
    let hub_update::Msg::Log(log) = manager.next().await else { panic!("not a log request") };
    assert!(log.cancel);

    client.containers.delete_container(delete(SYSTEM_NAMESPACE, "api-1")).await.unwrap();
    let hub_update::Msg::DeleteContainer(gone) = manager.next().await else { panic!("not a deletion") };
    assert_eq!(gone.name, "api-1");

    // The second Hub's watch of the first starts asynchronously: keep sending.
    let send_flows = async {
        loop {
            let flow = v1::Flow { node: "n1".into(), ..Default::default() };
            manager.send(v1::FlowBatch { flows: vec![flow], ..Default::default() });
            sleep(Duration::from_millis(50)).await;
        }
    };
    let watch = async {
        let mut flows = client.flows.watch_flows(v1::FlowsRequest::default()).await.unwrap();
        flows.message().await.unwrap().unwrap().to_owned_message()
    };
    let flow = tokio::select! {
        flow = watch => flow,
        () = send_flows => unreachable!(),
    };
    assert_eq!((flow.node.as_str(), flow.cluster.as_str()), ("n1", "eu"));

    let relay = v1::RelayRequest { cluster: "eu".into(), ..Default::default() };
    assert_eq!(code(b.internal(&api_key).relay(relay).await), Some(ErrorCode::PermissionDenied));

    // The Manager moves to the second Hub; the first must not mark it gone.
    let _moved = FakeManager::connect(b.internal(&api_key)).await;
    let second = b.addr.to_string();
    until("the second Hub holds eu", async || a.hub.holder("eu").await.as_ref() == Some(&second)).await;
    drop(manager);
    until("the first Hub lost eu", async || !a.hub.holds("eu")).await;
    sleep(Duration::from_millis(100)).await;
    assert!(a.table::<v1::Cluster>().get("", "eu").await.unwrap().status.connected);
}

/// Restarts the seeding on a stored state: the system DaemonSets come back to
/// their built-in form exactly once, with the ACME settings, and keep their
/// status.
async fn seed([store, _]: Stores) {
    let hub = TestHub::start_on(store.clone()).await;
    let changed = hub
        .table::<v1::DaemonSet>()
        .mutate(SYSTEM_NAMESPACE, "ingress", |d| {
            d.status.get_or_insert_default().desired = 2;
            d.template.get_or_insert_default().spec.get_or_insert_default().command = strings(&["changed"]);
            true
        })
        .await
        .unwrap();
    drop(hub);
    let config = Config { acme_directory: "https://pebble:14000/dir".into(), acme_ca: b"PEM".into(), ..config() };
    let mut version = 0;
    for round in 0..2 {
        let hub = TestHub::start_with(config.clone(), store.clone()).await;
        let ingress = hub.table::<v1::DaemonSet>().get(SYSTEM_NAMESPACE, "ingress").await.unwrap();
        let spec = &ingress.template.spec;
        assert_eq!(spec.command, ["atellar", "ingress", "run"]);
        assert_eq!(
            spec.env.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["ATELLAR_ACME_CA", "ATELLAR_ACME_DIRECTORY"]
        );
        assert_eq!(spec.mounts.len(), 1);
        assert_eq!((ingress.status.desired, &ingress.meta.id), (2, &changed.meta.id));
        let ca = hub.table::<v1::Config>().get(SYSTEM_NAMESPACE, "acme-ca").await.unwrap();
        assert_eq!(ca.data["ca.pem"], "PEM");
        let last = std::mem::replace(&mut version, ingress.meta.resource_version);
        assert!(round == 0 || last == version, "an unchanged DaemonSet is not written again");
    }
}

async fn certificates([store, _]: Stores) {
    let hub = TestHub::start_on(store).await;
    let admin = hub.admin();
    let host = "shop.example.com";
    let manager = hub.internal(&hub.join_manager("eu").await.api_key);
    let lease = |node: &str, host: &str| v1::AcquireAcmeLeaseRequest {
        node: node.into(),
        host: host.into(),
        ..Default::default()
    };
    assert_eq!(code(manager.acquire_acme_lease(lease("n1", host)).await), Some(ErrorCode::FailedPrecondition));

    let service = v1::Service {
        meta: system("shop").into(),
        ports: vec![v1::ServicePort { port: 80, ..Default::default() }],
        ..Default::default()
    };
    let request = v1::CreateServiceRequest { service: service.into(), ..Default::default() };
    admin.services.create_service(request).await.unwrap();
    let ingress = |name: &str, path: &str| v1::CreateIngressRequest {
        ingress: v1::Ingress {
            meta: system(name).into(),
            protocol: v1::IngressProtocol::Http.into(),
            host: host.into(),
            path: path.into(),
            service: "shop".into(),
            service_port: 80,
            ..Default::default()
        }
        .into(),
        ..Default::default()
    };
    let created = admin.ingresses.create_ingress(ingress("shop", "/")).await.unwrap().into_owned();
    assert!(!created.status.certificate_ready);

    for (node, granted) in [("n1", true), ("n2", false), ("n1", true)] {
        let answer = manager.acquire_acme_lease(lease(node, host)).await.unwrap().into_owned();
        assert_eq!(answer.granted, granted, "{node}");
    }
    assert_eq!(code(manager.acquire_acme_lease(lease("", host)).await), Some(ErrorCode::InvalidArgument));

    let challenge = |token: &str| v1::AcmeChallenge {
        token: token.into(),
        key_authorization: "auth".into(),
        host: host.into(),
        ..Default::default()
    };
    let challenges = async || {
        let configs = admin.configs.list_configs(v1::ListRequest::default()).await.unwrap().into_owned().items;
        configs.iter().filter(|c| c.meta.name.starts_with("acme-")).count()
    };
    manager.put_acme_challenge(challenge("one")).await.unwrap();
    manager.put_acme_challenge(challenge("left-behind")).await.unwrap();
    assert_eq!(code(manager.put_acme_challenge(challenge("")).await), Some(ErrorCode::InvalidArgument));
    assert_eq!(challenges().await, 2);
    let request = v1::DeleteAcmeChallengeRequest { token: "one".into(), ..Default::default() };
    manager.delete_acme_challenge(request).await.unwrap();
    assert_eq!(challenges().await, 1);

    let issue = |name: &str| {
        let identity = Identity::new(atellar_pki::Kind::Hub, "", "x").with_sans([name]);
        let issued = hub.hub.ca.issue(&identity, SystemTime::now()).unwrap();
        v1::Certificate { host: host.into(), cert_pem: issued.cert_pem, key_pem: issued.key_pem, ..Default::default() }
    };
    let (good, other) = (issue(host), issue("other.example.com"));
    let mismatched = v1::Certificate { key_pem: other.key_pem.clone(), ..good.clone() };
    for (name, bad) in [("another host", other), ("another key", mismatched)] {
        let err = manager.put_certificate(bad).await.err().unwrap();
        assert_eq!(err.code, ErrorCode::InvalidArgument, "{name}");
        assert!(err.message.unwrap().starts_with("certificate: "), "{name}");
    }
    manager.put_certificate(good).await.unwrap();
    assert_eq!(challenges().await, 0, "what an interrupted order left is removed");
    let ready = admin.ingresses.get_ingress(get(SYSTEM_NAMESPACE, "shop")).await.unwrap().into_owned();
    assert!(ready.status.certificate_ready);
    let second = admin.ingresses.create_ingress(ingress("shop-api", "/api")).await.unwrap().into_owned();
    assert!(second.status.certificate_ready, "the host has a certificate");
}

/// Ingresses with their own certificates show whether the Secret is good, and
/// do not take hosts, paths or ports of others of their class.
async fn ingresses([store, _]: Stores) {
    let hub = TestHub::start_on(store).await;
    let admin = hub.admin();
    let manager = hub.internal(&hub.join_manager("eu").await.api_key);
    let certificate = |names: &[&str]| {
        let identity = Identity::new(atellar_pki::Kind::Hub, "", "x").with_sans(names.iter().copied());
        hub.hub.ca.issue(&identity, SystemTime::now()).unwrap()
    };
    let secret = |cert_pem: &str, key_pem: &str| v1::Secret {
        meta: system("cert").into(),
        data: [("tls.crt", cert_pem), ("tls.key", key_pem)]
            .map(|(k, v)| (k.to_owned(), v.as_bytes().to_vec()))
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let create = async |ingress: v1::Ingress| {
        let request = v1::CreateIngressRequest { ingress: ingress.into(), ..Default::default() };
        admin.ingresses.create_ingress(request).await.map(|i| i.into_owned())
    };
    let ingress = |name: &str, hosts: &[&str], path: &str, tls_secret: &str| v1::Ingress {
        meta: system(name).into(),
        hosts: strings(hosts),
        path: path.into(),
        service: "web".into(),
        service_port: 80,
        tls_secret: tls_secret.into(),
        ..Default::default()
    };
    let port = |name: &str, port| v1::Ingress {
        protocol: v1::IngressProtocol::Tcp.into(),
        port,
        ..ingress(name, &[], "", "")
    };
    let status = async || {
        let ingress = admin.ingresses.get_ingress(get(SYSTEM_NAMESPACE, "web")).await.unwrap().into_owned();
        (ingress.status.certificate_ready, ingress.status.message.clone())
    };

    let web = create(ingress("web", &["a.com", "*.b.com"], "/", "cert")).await.unwrap();
    assert_eq!(web.status.message, "secret \"cert\": does not exist");
    let (good, other) = (certificate(&["a.com", "*.b.com"]), certificate(&["a.com"]));
    let request =
        v1::CreateSecretRequest { secret: secret(&good.cert_pem, &good.key_pem).into(), ..Default::default() };
    admin.secrets.create_secret(request).await.unwrap();
    assert_eq!(status().await, (true, String::new()));
    for (name, broken) in [
        ("a host is missing", secret(&other.cert_pem, &other.key_pem)),
        ("another key", secret(&good.cert_pem, &other.key_pem)),
        ("no PEM", secret("x", "y")),
        ("no key", v1::Secret { data: Default::default(), ..secret("", "") }),
    ] {
        admin.secrets.update_secret(broken).await.unwrap();
        let (ready, message) = status().await;
        assert!(!ready && message.starts_with("secret \"cert\": ") && !message.contains("KEY"), "{name}: {message}");
    }
    admin.secrets.update_secret(secret(&good.cert_pem, &good.key_pem)).await.unwrap();
    assert_eq!(status().await, (true, String::new()));
    admin.secrets.delete_secret(delete(SYSTEM_NAMESPACE, "cert")).await.unwrap();
    assert_eq!(status().await, (false, "secret \"cert\": does not exist".into()));

    // ACME is not asked for hosts with their own certificate.
    let lease = v1::AcquireAcmeLeaseRequest { node: "n1".into(), host: "a.com".into(), ..Default::default() };
    assert_eq!(code(manager.acquire_acme_lease(lease).await), Some(ErrorCode::FailedPrecondition));

    create(port("smtp", 25)).await.unwrap();
    let passthrough = v1::Ingress { tls_passthrough: true, ..ingress("x", &["a.com"], "", "") };
    let foreign = v1::Ingress { class: "own".into(), ..ingress("foreign", &["a.com"], "/", "") };
    for (ingress, want) in [
        (ingress("x", &["c.com", "a.com"], "/", "cert"), Err("a.com/ is already used by ingress atellar-system/web")),
        (port("x", 25), Err("port 25 is already used by ingress atellar-system/smtp")),
        (ingress("x", &["a.com"], "/api", ""), Err("takes its certificate from secret atellar-system/cert")),
        (passthrough, Err("a.com/ is already used")),
        (ingress("api", &["a.com"], "/api", "cert"), Ok(())),
        (foreign, Ok(())),
    ] {
        let result = create(ingress).await;
        match want {
            Ok(()) => drop(result.unwrap()),
            Err(want) => {
                let message = result.unwrap_err().message.unwrap();
                assert!(message.contains(want), "{message:?}, want {want:?}");
            }
        }
    }

    // An ACME certificate is ready once every host has one.
    create(ingress("two", &["one.com", "two.com"], "/", "")).await.unwrap();
    for (host, ready) in [("one.com", false), ("two.com", true)] {
        let issued = certificate(&[host]);
        let (cert_pem, key_pem) = (issued.cert_pem.clone(), issued.key_pem.clone());
        let request = v1::Certificate { host: host.into(), cert_pem, key_pem, ..Default::default() };
        manager.put_certificate(request).await.unwrap();
        let two = admin.ingresses.get_ingress(get(SYSTEM_NAMESPACE, "two")).await.unwrap().into_owned();
        assert_eq!(two.status.certificate_ready, ready, "{host}");
    }
}

/// What a Manager reports is stored, and what its first snapshot leaves out is
/// removed, but only of its own cluster.
async fn manager_state([store, _]: Stores) {
    let hub = TestHub::start_on(store).await;
    let api_key = hub.join_manager("eu").await.api_key;
    let node = |name: &str, cluster: &str| v1::Node {
        meta: named(name).into(),
        cluster: cluster.into(),
        status: v1::NodeStatus { backbone_ip: "100.64.0.1".into(), ..Default::default() }.into(),
        ..Default::default()
    };
    let path = |a: &str, b: &str| v1::Path {
        meta: named(&format!("{a}--{b}")).into(),
        node_a: a.into(),
        node_b: b.into(),
        ..Default::default()
    };
    let segment = |name: &str, cluster: &str| v1::Segment {
        meta: named(name).into(),
        cluster: cluster.into(),
        ..Default::default()
    };
    for node in [node("e1", "eu"), node("u1", "us")] {
        hub.table().create(node, "").await.unwrap();
    }
    for path in [path("e1", "gone"), path("u1", "e1")] {
        hub.table().create(path, "").await.unwrap();
    }
    for segment in [v1::Segment { trusted: true, ..segment("kept", "eu") }, segment("gone", "eu"), segment("us", "us")]
    {
        hub.table().create(segment, "").await.unwrap();
    }
    let bare = v1::Container { owner: String::new(), ..container("bare", "eu") };
    for container in [container("stale", "eu"), container("theirs", "us"), bare] {
        hub.table().create(container, "").await.unwrap();
    }

    let mut manager = FakeManager::connect(hub.internal(&api_key)).await;
    manager.until("the first snapshot", Mirror::synced).await;
    let mut reported = node("e1", "eu");
    let status = reported.status.get_or_insert_default();
    (status.agent_version, status.backbone_ip) = ("2".into(), "6.6.6.6".into());
    let stolen = v1::Node { status: reported.status.clone(), ..node("u1", "eu") };
    let kept = v1::Segment { cidr: "10.0.0.0/24".into(), ..segment("kept", "eu") };
    manager.send_state([
        put(reported),
        put(stolen),
        put(container("api-1", "eu")),
        put(container("foreign", "us")),
        put(kept),
        put(path("e1", "e2")),
    ]);
    let names = async |kind: Kind| {
        let objects = hub.store.list(kind, &Default::default()).await.unwrap();
        let mut names: Vec<_> = objects.iter().map(|o| o.meta().name.clone()).collect();
        names.sort_unstable();
        names
    };
    until("the snapshot is applied", async || !names(Kind::Containers).await.contains(&"stale".to_owned())).await;
    until("the paths are pruned", async || !names(Kind::Paths).await.contains(&"e1--gone".to_owned())).await;
    assert_eq!(names(Kind::Containers).await, ["api-1", "bare", "theirs"]);
    assert_eq!(names(Kind::Segments).await, ["kept", "us"]);
    assert_eq!(names(Kind::Paths).await, ["e1--e2", "u1--e1"]);
    let nodes = hub.table::<v1::Node>();
    let (own, foreign) = (nodes.get("", "e1").await.unwrap(), nodes.get("", "u1").await.unwrap());
    assert_eq!((own.status.agent_version.as_str(), own.status.backbone_ip.as_str()), ("2", "100.64.0.1"));
    assert_eq!(foreign.status.agent_version, "");
    let kept = hub.table::<v1::Segment>().get("", "kept").await.unwrap();
    assert!(kept.trusted && kept.cidr == "10.0.0.0/24");

    let gone = v1::Change { key: format!("containers/{SYSTEM_NAMESPACE}/api-1"), ..Default::default() };
    manager.send(v1::Changes { changes: vec![gone], ..Default::default() });
    until("the container is gone", async || names(Kind::Containers).await == ["bare", "theirs"]).await;

    let event = v1::Event { meta: system("e").into(), reason: "Started".into(), count: 1, ..Default::default() };
    manager.send(v1::Event { count: 2, ..event.clone() });
    manager.send(v1::Event { count: 3, ..event });
    let events = hub.table::<v1::Event>();
    until("the event is updated", async || {
        events.find(SYSTEM_NAMESPACE, "e").await.unwrap().is_some_and(|e| e.count == 3 && e.cluster == "eu")
    })
    .await;

    // Deleting the cluster ends the stream.
    let connected = hub.table::<v1::Cluster>().get("", "eu").await.unwrap();
    assert!(connected.status.connected && connected.status.manager_version == "test");
    hub.admin().clusters.delete_cluster(delete("", "eu")).await.ok();
    drop(manager);
    until("the stream is gone", async || !hub.hub.holds("eu")).await;
}

/// A change reaches a Manager's stream well under 100 ms after the call.
async fn changes_are_fast([store, _]: Stores) {
    let hub = TestHub::start_on(store).await;
    let configs = hub.admin().configs;
    let mut manager = FakeManager::connect(hub.internal(&hub.join_manager("eu").await.api_key)).await;
    manager.until("the first snapshot", Mirror::synced).await;
    let mut took = Vec::new();
    for i in 0..10 {
        sleep(Duration::from_millis(80)).await;
        let name = format!("c{i}");
        let config = v1::Config { meta: system(&name).into(), ..Default::default() };
        let start = Instant::now();
        configs.create_config(v1::CreateConfigRequest { config: config.into(), ..Default::default() }).await.unwrap();
        let key = format!("configs/{SYSTEM_NAMESPACE}/{name}");
        manager.until("the change", |state| state.items().contains_key(&key)).await;
        took.push(start.elapsed());
    }
    took.sort_unstable();
    println!("create to Manager stream: median {:?}, slowest {:?}", took[5], took[9]);
    assert!(took[5] < Duration::from_millis(100), "{took:?}");
    let feed = manager.state.items();
    assert!(matches!(feed["cluster_config/eu"].kind, Some(ResourceKind::ClusterConfig(_))));
}

/// A reader that cannot keep up gets an error instead of a log with a gap.
async fn slow_log_readers([store, _]: Stores) {
    let hub = TestHub::start_on(store).await;
    let api_key = hub.join_manager("eu").await.api_key;
    hub.table().create(container("api-1", "eu"), "").await.unwrap();
    let client = hub.admin().containers;
    let request = v1::LogsRequest {
        namespace: SYSTEM_NAMESPACE.into(),
        name: "api-1".into(),
        follow: true,
        ..Default::default()
    };
    let early = client.logs(request.clone()).await.unwrap().message().await.err().unwrap();
    assert_eq!(early.message.as_deref(), Some("the container's cluster is not connected"));

    let mut manager = FakeManager::connect(hub.internal(&api_key)).await;
    manager.until("the first snapshot", Mirror::synced).await;
    let ask = async {
        let hub_update::Msg::Log(log) = manager.next().await else { panic!("not a log request") };
        // Random, or compression would make it small.
        let noise = hex::encode(rand::random::<[u8; 10_000]>());
        for i in 0..2000 {
            let line = v1::LogLine { text: format!("{i} {noise}"), ..Default::default() };
            manager.send(v1::LogData { id: log.id.clone(), lines: vec![line], ..Default::default() });
        }
        let hub_update::Msg::Log(end) = manager.next().await else { panic!("not a log request") };
        assert_eq!((end.id, end.cancel), (log.id, true));
    };
    let read = async {
        let mut logs = client.logs(request).await.unwrap();
        // Reads nothing until the Hub gave up.
        until("the reader is dropped", async || hub.hub.logs.lock().unwrap().is_empty()).await;
        let mut next = 0;
        let end = loop {
            match logs.message().await {
                Ok(line) => {
                    let text = line.unwrap().to_owned_message().text;
                    assert_eq!(text.split_once(' ').unwrap().0.parse(), Ok(next), "no gap");
                }
                Err(e) => break e,
            }
            next += 1;
        };
        assert_eq!((end.code, end.message.as_deref()), (ErrorCode::Unavailable, Some("client too slow; watch again")));
    };
    tokio::join!(ask, read);
}

async fn watches([store, other]: Stores) {
    let hub = TestHub::start_on(store).await;
    let other = TestHub::start_on(other).await;
    let writer = other.admin().configs;
    let config = |name: &str| v1::CreateConfigRequest {
        config: v1::Config { meta: system(name).into(), ..Default::default() }.into(),
        ..Default::default()
    };
    writer.create_config(config("before")).await.unwrap();
    let reader = hub.admin().configs;
    let request = v1::WatchRequest { namespace: SYSTEM_NAMESPACE.into(), ..Default::default() };
    let mut watch = reader.watch_configs(request).await.unwrap();
    let mut next = async || {
        loop {
            let event = timeout(Duration::from_secs(5), watch.message()).await.expect("no event").unwrap();
            let event = event?.to_owned_message();
            // The Hub marks the end of the current state by a bookmark, if at all.
            if event.object.is_set() {
                return Some((event.r#type.as_known().unwrap(), event.object.meta.name.clone()));
            }
        }
    };
    assert_eq!(next().await, Some((EventType::Added, "before".into())));
    writer.create_config(config("after")).await.unwrap();
    assert_eq!(next().await, Some((EventType::Added, "after".into())));
    writer.delete_config(delete(SYSTEM_NAMESPACE, "before")).await.unwrap();
    assert_eq!(next().await, Some((EventType::Deleted, "before".into())));
    hub.shutdown.cancel();
    assert_eq!(timeout(Duration::from_secs(5), next()).await, Ok(None), "watches end with the Hub");
}

/// Hubs that start at the same time on an empty database agree on the CA.
async fn one_ca([a, b]: Stores) {
    let (a, b) = tokio::join!(TestHub::start_on(a), TestHub::start_on(b));
    assert_eq!(a.hub.ca_pem(), b.hub.ca_pem());
    let namespaces = a.table::<v1::Namespace>().list(&Default::default()).await.unwrap();
    assert_eq!(namespaces.len(), 1);
}

/// Of the same creation at two Hubs one fails, and its request ID is not taken.
async fn only_one_name_wins([a, b]: Stores) {
    let (a, b) = (TestHub::start_on(a).await, TestHub::start_on(b).await);
    let (a, b) = (a.admin(), b.admin());
    let namespace = v1::Namespace { meta: named("team").into(), ..Default::default() };
    let (a, b) = tokio::join!(create_namespace(&a, namespace.clone()), create_namespace(&b, namespace));
    let mut codes = [code(a), code(b)];
    codes.sort_by_key(Option::is_some);
    assert_eq!(codes, [None, Some(ErrorCode::AlreadyExists)]);
}
