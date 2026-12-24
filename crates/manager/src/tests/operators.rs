//! Custom objects from the API to the containers on a node.

#[path = "../../../operator/examples/redis.rs"]
#[expect(dead_code, reason = "the main function of the example")]
mod redis;

use atellar_api::v1::FieldType;
use v1::__buffa::oneof::{env_var, mount};

use super::*;

const TEMPLATE: &str = r#"
- secret: {data: {password: "{{ random.password }}"}}
- deployment:
    replicas: "{{ replicas }}"
    template:
      spec:
        image: "postgres:{{ version }}"
        env: [{name: PG_, secret: {name: "{{ name }}"}}]
"#;

impl Fixture {
    async fn create_kind(&self, name: &str, template: &str) {
        let field = |name: &str, ty: FieldType, default: &str| v1::Field {
            name: name.into(),
            r#type: ty.into(),
            default: Some(default.into()),
            ..Default::default()
        };
        let kind = v1::CustomKind {
            meta: meta("", name).into(),
            fields: vec![field("version", FieldType::String, "8"), field("replicas", FieldType::Int, "1")],
            template: template.into(),
            ..Default::default()
        };
        self.admin.kinds.create_kind(v1::CreateKindRequest { kind: kind.into(), ..Default::default() }).await.unwrap();
    }

    async fn create_object(&self, kind: &str, name: &str) {
        let object = v1::CustomObject { meta: meta("web", name).into(), kind: kind.into(), ..Default::default() };
        let request = v1::CreateObjectRequest { object: object.into(), ..Default::default() };
        self.admin.objects.create_object(request).await.unwrap();
    }

    async fn object(&self, kind: &str, name: &str) -> v1::CustomObject {
        self.admin.objects.get_object(object(kind, name)).await.unwrap().into_owned()
    }

    async fn create_role(&self, name: &str, scopes: &[&str]) {
        let scopes = scopes.iter().map(|s| (*s).to_owned()).collect();
        let role = v1::Role { meta: meta("", name).into(), scopes, ..Default::default() };
        self.admin.roles.create_role(v1::CreateRoleRequest { role: role.into(), ..Default::default() }).await.unwrap();
    }
}

fn object(kind: &str, name: &str) -> v1::ObjectRequest {
    v1::ObjectRequest { kind: kind.into(), namespace: "web".into(), name: name.into(), ..Default::default() }
}

fn deployment(name: &str, spec: v1::ContainerSpec) -> v1::Deployment {
    v1::Deployment {
        meta: meta("web", name).into(),
        replicas: 1,
        template: v1::Template { spec: spec.into(), ..Default::default() }.into(),
        ..Default::default()
    }
}

async fn create_deployment(client: &Client, deployment: v1::Deployment) -> Result<(), ConnectError> {
    let request = v1::CreateDeploymentRequest { deployment: deployment.into(), ..Default::default() };
    client.deployments.create_deployment(request).await.map(drop)
}

impl Agent {
    /// The container of a Deployment that runs `image` and has an address.
    async fn running(&mut self, deployment: &str, image: &str) -> v1::Container {
        let owner = format!("deployment/{deployment}");
        self.until(&format!("{image} of {deployment}"), |a| {
            let mut containers = a.containers().into_iter();
            containers.find(|c| c.owner == owner && c.spec.image == image && !c.status.ipv4.is_empty()).cloned()
        })
        .await
    }

    async fn gone(&mut self, deployment: &str) {
        let owner = format!("deployment/{deployment}");
        self.until("its containers to go", |a| a.containers().iter().all(|c| c.owner != owner).then_some(())).await;
    }
}

#[tokio::test]
async fn templates_run() {
    let fixture = Fixture::start().await;
    let replica = fixture.replica(Arc::new(Memory::default())).await;
    let joined = fixture.join_node(&replica, "n1").await;
    let mut agent = replica.agent("n1", &joined.api_key, &[]);
    fixture.connected().await;
    fixture.create_kind("postgres", TEMPLATE).await;

    let start = Instant::now();
    fixture.create_object("postgres", "mydb").await;
    let first = agent.running("mydb", "postgres:8").await;
    println!("create object to its container on the node: {:?}", start.elapsed());
    agent.report(&first, ContainerPhase::Running);
    eventually("the object to be ready", async || fixture.object("postgres", "mydb").await.status.ready.then_some(()))
        .await;

    // A change by hand is repaired: whatever it started is replaced.
    let mut changed = fixture.admin.deployments.get_deployment(get("web", "mydb")).await.unwrap().into_owned();
    changed.template.get_or_insert_default().spec.get_or_insert_default().image = "evil".into();
    fixture.admin.deployments.update_deployment(changed).await.unwrap();
    eventually("the repair", async || {
        let d = fixture.admin.deployments.get_deployment(get("web", "mydb")).await.ok()?.into_owned();
        (d.template.spec.image == "postgres:8" && d.status.revision == 3).then_some(())
    })
    .await;

    let mut next = fixture.object("postgres", "mydb").await;
    next.spec.insert("version".into(), "9".into());
    fixture.admin.objects.update_object(next).await.unwrap();
    agent.running("mydb", "postgres:9").await;

    fixture.admin.objects.delete_object(object("postgres", "mydb")).await.unwrap();
    agent.gone("mydb").await;
}

/// The example of the SDK runs with the credential of its container.
#[tokio::test]
async fn an_operator_runs_with_the_rights_of_its_role() {
    let fixture = Fixture::start().await;
    let replica = fixture.replica(Arc::new(Memory::default())).await;
    let joined = fixture.join_node(&replica, "n1").await;
    let mut agent = replica.agent("n1", &joined.api_key, &[]);
    fixture.connected().await;
    fixture.create_kind("redis", "").await;
    fixture.create_role("redis-operator", &["objects/redis:write", "deployments:write", "services:write"]).await;
    fixture.create_role("strong", &["admin"]).await;
    let spec = v1::ContainerSpec { image: "op".into(), role: "redis-operator".into(), ..Default::default() };
    create_deployment(&fixture.admin, deployment("op", spec)).await.unwrap();

    // What the container finds in its environment and its mount.
    let container = agent.running("op", "op").await;
    let env = |name: &str| {
        let var = container.spec.env.iter().find(|e| e.name == name).unwrap();
        let Some(env_var::Source::Value(value)) = &var.source else { panic!("{var:?}") };
        value.clone()
    };
    let [mounted] = &container.spec.mounts[..] else { panic!("{:?}", container.spec.mounts) };
    assert_eq!(env("ATELLAR_TOKEN_FILE"), format!("{}/token", mounted.path));
    let Some(mount::Source::Secret(secret)) = &mounted.source else { panic!("{mounted:?}") };
    let secret = &agent.wanted.items()[&format!("secrets/web/{}", secret.name)];
    let Some(ResourceKind::Secret(secret)) = &secret.kind else { panic!("{secret:?}") };
    let token = String::from_utf8(secret.data["token"].clone()).unwrap();
    let client = Client::new(&env("ATELLAR_HUB"), &token, &env("ATELLAR_CA")).unwrap();
    let (hub, namespace) = (client.clone(), env("ATELLAR_NAMESPACE"));
    let operator = tokio::spawn(async move {
        atellar_operator::run_with(hub, &namespace, "redis", redis::reconcile).await;
    });
    let _operator = AbortOnDropHandle::new(operator);

    fixture.create_object("redis", "cache").await;
    let cache = agent.running("cache", "redis:8").await;
    eventually("the status", async || {
        (fixture.object("redis", "cache").await.status.message == "0 of 1 replicas are ready").then_some(())
    })
    .await;
    agent.report(&cache, ContainerPhase::Running);
    eventually("the object to be ready", async || fixture.object("redis", "cache").await.status.ready.then_some(()))
        .await;
    fixture
        .admin
        .services
        .delete_service(v1::DeleteRequest { namespace: "web".into(), name: "cache".into(), ..Default::default() })
        .await
        .unwrap();
    eventually("the Service to be back", async || fixture.admin.services.get_service(get("web", "cache")).await.ok())
        .await;

    // It cannot get more rights than its role has.
    let denied = |result: Result<(), ConnectError>| result.unwrap_err().code == ErrorCode::PermissionDenied;
    let strong = v1::ContainerSpec { image: "x".into(), role: "strong".into(), ..Default::default() };
    assert!(denied(create_deployment(&client, deployment("evil", strong.clone())).await));
    assert!(denied(client.deployments.update_deployment(deployment("op", strong)).await.map(drop)));
    let elsewhere = v1::ListRequest { namespace: "atellar-system".into(), ..Default::default() };
    assert!(denied(client.deployments.list_deployments(elsewhere).await.map(drop)));
    assert!(denied(
        client.secrets.list_secrets(v1::ListRequest { namespace: "web".into(), ..Default::default() }).await.map(drop)
    ));

    fixture.admin.objects.delete_object(object("redis", "cache")).await.unwrap();
    agent.gone("cache").await;
}

/// Env vars are read when a container starts, so it takes new ones.
#[tokio::test]
async fn changed_env_values_roll_out() {
    let fixture = Fixture::start().await;
    let replica = fixture.replica(Arc::new(Memory::default())).await;
    let joined = fixture.join_node(&replica, "n1").await;
    let mut agent = replica.agent("n1", &joined.api_key, &[]);
    fixture.connected().await;
    let config = |name: &str, value: &str| {
        let data = [("LEVEL".to_owned(), value.to_owned())].into_iter().collect();
        v1::Config { meta: meta("web", name).into(), data, ..Default::default() }
    };
    for name in ["env", "files"] {
        let request = v1::CreateConfigRequest { config: config(name, "info").into(), ..Default::default() };
        fixture.admin.configs.create_config(request).await.unwrap();
    }
    let reference = |name: &str| v1::KeyRef { name: name.into(), ..Default::default() }.into();
    let env = v1::EnvVar { source: Some(env_var::Source::Config(reference("env"))), ..Default::default() };
    let source = Some(mount::Source::Config(reference("files")));
    let mount = v1::Mount { path: "/etc/app".into(), source, ..Default::default() };
    let spec = v1::ContainerSpec { image: "app".into(), env: vec![env], mounts: vec![mount], ..Default::default() };
    create_deployment(&fixture.admin, deployment("app", spec)).await.unwrap();
    let old = agent.running("app", "app").await;
    agent.report(&old, ContainerPhase::Running);

    // Files change in place: the node gets the values, the container stays.
    fixture.admin.configs.update_config(config("files", "debug")).await.unwrap();
    agent
        .until("the new file", |a| match &a.wanted.items()["configs/web/files"].kind {
            Some(ResourceKind::Config(c)) => (c.data["LEVEL"] == "debug").then_some(()),
            _ => None,
        })
        .await;
    sleep(Duration::from_millis(300)).await;
    let request = v1::ListRequest { namespace: "web".into(), ..Default::default() };
    assert_eq!(fixture.admin.containers.list_containers(request).await.unwrap().into_owned().items.len(), 1);

    fixture.admin.configs.update_config(config("env", "debug")).await.unwrap();
    let new = agent
        .until("a new container", |a| {
            let containers = a.containers();
            assert!(
                containers.iter().any(|c| c.meta.name == old.meta.name),
                "the old one stays until the new one is ready"
            );
            containers.into_iter().find(|c| c.meta.name != old.meta.name && !c.status.ipv4.is_empty()).cloned()
        })
        .await;
    assert_ne!(new.revision, old.revision);
    agent.report(&new, ContainerPhase::Running);
    agent.until("the old container to go", |a| (a.containers().len() == 1).then_some(())).await;
}
