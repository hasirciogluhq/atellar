use atellar_api::v1::FieldType;

use super::*;

const TEMPLATE: &str = r#"
- secret: {data: {password: "{{ random.password }}"}}
- deployment:
    replicas: "{{ replicas }}"
    template: {spec: {image: "postgres:{{ version }}"}}
- service: {selector: {app: "{{ name }}"}, ports: [{port: 5432}]}
"#;

fn postgres(template: &str) -> v1::CustomKind {
    let field = |name: &str, ty: FieldType, default: Option<&str>| v1::Field {
        name: name.into(),
        r#type: ty.into(),
        default: default.map(Into::into),
        ..Default::default()
    };
    v1::CustomKind {
        meta: named("postgres").into(),
        fields: vec![field("version", FieldType::String, None), field("replicas", FieldType::Int, Some("1"))],
        template: template.into(),
        ..Default::default()
    }
}

fn mydb(spec: &[(&str, &str)]) -> v1::CustomObject {
    v1::CustomObject {
        meta: shop("mydb").into(),
        kind: "postgres".into(),
        spec: spec.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(),
        ..Default::default()
    }
}

fn shop(name: &str) -> v1::Meta {
    v1::Meta { namespace: "shop".into(), ..named(name) }
}

fn at(name: &str) -> v1::ObjectRequest {
    v1::ObjectRequest { kind: "postgres".into(), namespace: "shop".into(), name: name.into(), ..Default::default() }
}

fn deployment(name: &str, image: &str, role: &str) -> v1::Deployment {
    let spec = v1::ContainerSpec { image: image.into(), role: role.into(), ..Default::default() };
    v1::Deployment {
        meta: shop(name).into(),
        template: v1::Template { spec: spec.into(), ..Default::default() }.into(),
        ..Default::default()
    }
}

pub(super) async fn create_kind(client: &Client, kind: v1::CustomKind) -> Result<v1::CustomKind, ConnectError> {
    let request = v1::CreateKindRequest { kind: kind.into(), ..Default::default() };
    Ok(client.kinds.create_kind(request).await?.into_owned())
}

pub(super) async fn create_object(client: &Client, object: v1::CustomObject) -> Result<v1::CustomObject, ConnectError> {
    let request = v1::CreateObjectRequest { object: object.into(), ..Default::default() };
    Ok(client.objects.create_object(request).await?.into_owned())
}

async fn create_deployment(client: &Client, deployment: v1::Deployment) -> Result<v1::Deployment, ConnectError> {
    let request = v1::CreateDeploymentRequest { deployment: deployment.into(), ..Default::default() };
    Ok(client.deployments.create_deployment(request).await?.into_owned())
}

pub(super) async fn create_role(client: &Client, name: &str, scopes: &[&str]) {
    let role = v1::Role { meta: named(name).into(), scopes: strings(scopes), ..Default::default() };
    client.roles.create_role(v1::CreateRoleRequest { role: role.into(), ..Default::default() }).await.unwrap();
}

/// A Hub with a connected cluster and the namespace `shop`.
async fn start(store: Arc<dyn Store>) -> TestHub {
    let hub = TestHub::start_on(store).await;
    let cluster = v1::Cluster { meta: named("eu").into(), ..Default::default() };
    let request = v1::CreateClusterRequest { cluster: cluster.into(), ..Default::default() };
    hub.admin().clusters.create_cluster(request).await.unwrap();
    let clusters = hub.table::<v1::Cluster>();
    let connect = |c: &mut v1::Cluster| {
        c.status.get_or_insert_default().connected = true;
        true
    };
    clusters.mutate("", "eu", connect).await.unwrap();
    create_namespace(&hub.admin(), v1::Namespace { meta: named("shop").into(), ..Default::default() }).await.unwrap();
    hub
}

pub(super) async fn custom_objects([store, _]: Stores) {
    let hub = start(store).await;
    let admin = hub.admin();
    let no_kind = create_object(&admin, mydb(&[("version", "17")])).await;
    assert_eq!(code(no_kind), Some(ErrorCode::NotFound));
    create_kind(&admin, postgres("")).await.unwrap();
    let bad_name = v1::CustomObject { meta: shop("a/b").into(), ..mydb(&[("version", "17")]) };
    for (name, object, want) in [
        ("missing field", mydb(&[]), Some(ErrorCode::InvalidArgument)),
        ("unknown field", mydb(&[("version", "17"), ("size", "1")]), Some(ErrorCode::InvalidArgument)),
        ("wrong type", mydb(&[("version", "17"), ("replicas", "x")]), Some(ErrorCode::InvalidArgument)),
        ("bad name", bad_name, Some(ErrorCode::InvalidArgument)),
        ("fine", mydb(&[("version", "17")]), None),
        ("same name", mydb(&[("version", "17")]), Some(ErrorCode::AlreadyExists)),
    ] {
        assert_eq!(code(create_object(&admin, object).await), want, "{name}");
    }

    let object = admin.objects.get_object(at("mydb")).await.unwrap().into_owned();
    assert_eq!((object.meta.name.as_str(), object.spec["replicas"].as_str()), ("mydb", "1"));
    let ready = v1::ObjectStatus { ready: true, message: "up".into(), ..Default::default() };
    let v1::ObjectRequest { kind, namespace, name, .. } = at("mydb");
    let request =
        v1::UpdateObjectStatusRequest { kind, namespace, name, status: ready.clone().into(), ..Default::default() };
    admin.objects.update_object_status(request).await.unwrap();
    let mut next = admin.objects.get_object(at("mydb")).await.unwrap().into_owned();
    next.spec.insert("replicas".into(), "3".into());
    next.status = None.into();
    let updated = admin.objects.update_object(next).await.unwrap().into_owned();
    assert_eq!((updated.spec["replicas"].as_str(), updated.status.as_option()), ("3", Some(&ready)));

    // Scopes on one kind say nothing about others.
    create_role(&admin, "postgres-admin", &["objects/postgres:write"]).await;
    let user = hub.client(&hub.user("pia", "postgres-admin", "shop").await);
    let list =
        |kind: &str| v1::ListObjectsRequest { kind: kind.into(), namespace: "shop".into(), ..Default::default() };
    assert_eq!(user.objects.list_objects(list("postgres")).await.unwrap().into_owned().items, [updated]);
    create_kind(&admin, v1::CustomKind { meta: named("redis").into(), ..Default::default() }).await.unwrap();
    assert_eq!(code(user.objects.list_objects(list("redis")).await), Some(ErrorCode::PermissionDenied));
    let redis = v1::CustomObject { kind: "redis".into(), ..mydb(&[]) };
    assert_eq!(code(create_object(&user, redis).await), Some(ErrorCode::PermissionDenied));
    assert_eq!(code(create_kind(&user, postgres("")).await), Some(ErrorCode::PermissionDenied));

    // What an operator applies belongs to the object and goes with it.
    let config = |value: &str| {
        let meta = v1::Meta { owner: "postgres/mydb".into(), ..shop("settings") };
        let data = [("a".to_owned(), value.to_owned())].into_iter().collect();
        resource(v1::Config { meta: meta.into(), data, ..Default::default() })
    };
    let apply = async |config| {
        admin.objects.apply(v1::ApplyRequest { resource: Some(config).into(), ..Default::default() }).await
    };
    let first = apply(config("1")).await.unwrap().into_owned();
    assert_eq!(apply(config("1")).await.unwrap().into_owned(), first, "nothing to change");
    assert_ne!(apply(config("2")).await.unwrap().into_owned(), first);
    let audit = admin.audit.list_audit(v1::ListAuditRequest::default()).await.unwrap().into_owned();
    assert_eq!(audit.items.iter().filter(|e| e.action.ends_with("/Apply")).count(), 2);
    let foreign = v1::Config { meta: shop("settings").into(), ..Default::default() };
    assert_eq!(code(apply(resource(foreign)).await), Some(ErrorCode::AlreadyExists));
    let orphan =
        v1::Config { meta: v1::Meta { owner: "postgres/gone".into(), ..shop("orphan") }.into(), ..Default::default() };
    assert_eq!(code(apply(resource(orphan)).await), Some(ErrorCode::FailedPrecondition));

    assert_eq!(code(admin.kinds.delete_kind(delete("", "postgres")).await), Some(ErrorCode::FailedPrecondition));
    admin.objects.delete_object(at("mydb")).await.unwrap();
    until("the owned Config is gone", async || {
        hub.table::<v1::Config>().find("shop", "settings").await.unwrap().is_none()
    })
    .await;
    admin.kinds.delete_kind(delete("", "postgres")).await.unwrap();
}

pub(super) async fn templates([store, other]: Stores) {
    let hub = start(store).await;
    // Replicas do the same work without getting in each other's way.
    let _replica = TestHub::start_on(other).await;
    let admin = hub.admin();
    let bad = create_kind(&admin, postgres("- deployment: {template: {spec: {image: '{{ nope }}'}}}")).await;
    assert!(bad.unwrap_err().message.unwrap().contains("nope"));
    let mut kind = create_kind(&admin, postgres(TEMPLATE)).await.unwrap();
    let created = create_object(&admin, mydb(&[("version", "17")])).await.unwrap();

    let deployments = hub.table::<v1::Deployment>();
    let services = hub.table::<v1::Service>();
    let secrets = hub.table::<v1::Secret>();
    let image = async || Some(deployments.find("shop", "mydb").await.unwrap()?.template.spec.image.clone());
    until("the Deployment", async || image().await.as_deref() == Some("postgres:17")).await;
    until("the Service", async || services.find("shop", "mydb").await.unwrap().is_some()).await;
    let password = async || {
        let secret = admin.secrets.get_secret(get("shop", "mydb")).await.ok()?.into_owned();
        String::from_utf8(secret.data["password"].clone()).ok()
    };
    // The resources are made at the same time, so this one can be the last.
    until("the Secret", async || password().await.is_some()).await;
    let first = password().await.unwrap();
    assert_eq!(first.len(), 32);

    // The status follows the containers.
    let status = async || admin.objects.get_object(at("mydb")).await.unwrap().into_owned();
    until("waiting", async || status().await.status.message == "waiting for deployments mydb").await;
    let up = |d: &mut v1::Deployment| {
        let status = d.status.get_or_insert_default();
        (status.ready_replicas, status.updated_replicas) = (1, 1);
        true
    };
    deployments.mutate("shop", "mydb", up).await.unwrap();
    until("ready", async || status().await.status.ready).await;
    assert!(status().await.random.is_empty(), "random values are not shown");

    // Changed and deleted by hand.
    deployments
        .mutate("shop", "mydb", |d| {
            d.template.get_or_insert_default().spec.get_or_insert_default().image = "evil:1".into();
            true
        })
        .await
        .unwrap();
    until("the image is repaired", async || image().await.as_deref() == Some("postgres:17")).await;
    admin.deployments.delete_deployment(delete("shop", "mydb")).await.unwrap();
    admin.secrets.delete_secret(delete("shop", "mydb")).await.unwrap();
    until("both are back", async || image().await.is_some() && password().await.is_some()).await;
    assert_eq!(password().await.unwrap(), first);

    // A new spec and a new template.
    let next = mydb(&[("version", "18"), ("replicas", "2")]);
    admin.objects.update_object(next).await.unwrap();
    until("the new version", async || image().await.as_deref() == Some("postgres:18")).await;
    assert_eq!(password().await.unwrap(), first);
    let secret = secrets.get("shop", "mydb").await.unwrap();
    assert_eq!(secret.history.len(), 1, "an unchanged Secret is not written again");
    kind.template = TEMPLATE.split("- service").next().unwrap().to_owned();
    let mut kind = admin.kinds.update_kind(kind).await.unwrap().into_owned();
    until("the Service is gone", async || services.find("shop", "mydb").await.unwrap().is_none()).await;

    // Not over what belongs to somebody else.
    let config = v1::Config { meta: shop("mydb").into(), ..Default::default() };
    admin.configs.create_config(v1::CreateConfigRequest { config: config.into(), ..Default::default() }).await.unwrap();
    kind.template += "\n- config: {data: {a: b}}\n";
    admin.kinds.update_kind(kind).await.unwrap();
    until("the conflict is shown", async || status().await.status.message.contains("does not belong")).await;

    admin.objects.delete_object(at("mydb")).await.unwrap();
    until("everything is gone", async || image().await.is_none() && password().await.is_none()).await;
    assert!(hub.table::<v1::Config>().find("shop", "mydb").await.unwrap().is_some(), "not owned");
    let again = create_object(&admin, mydb(&[("version", "17")])).await.unwrap();
    assert_ne!(again.meta.id, created.meta.id);
    until("a new password", async || password().await.is_some_and(|p| p != first)).await;

    admin.namespaces.delete_namespace(delete("", "shop")).await.unwrap();
    sleep(Duration::from_millis(200)).await;
    for kind in Kind::ALL.iter().filter(|k| k.namespaced()) {
        let left = hub.store.list(*kind, &atellar_store::ListOptions::namespace("shop")).await.unwrap();
        assert_eq!(left, [], "left in a deleted namespace");
    }
}

pub(super) async fn objects_become_resources_fast([store, _]: Stores) {
    let hub = start(store).await;
    let admin = hub.admin();
    create_kind(&admin, postgres(TEMPLATE.split("- service").next().unwrap())).await.unwrap();
    let mut events = hub.store.subscribe();
    let mut took = Vec::new();
    for i in 0..20 {
        let name = format!("db{i}");
        let object = v1::CustomObject { meta: shop(&name).into(), ..mydb(&[("version", "17")]) };
        let start = Instant::now();
        create_object(&admin, object).await.unwrap();
        loop {
            let event = timeout(Duration::from_secs(5), events.recv()).await.unwrap().unwrap();
            if event.kind == Kind::Deployments && event.object.is_some_and(|o| o.meta().name == name) {
                break;
            }
        }
        took.push(start.elapsed());
    }
    took.sort_unstable();
    println!("create object to its Deployment: median {:?}, slowest {:?}", took[10], took[19]);
    assert!(took[10] < Duration::from_millis(100), "{took:?}");
}

pub(super) async fn versions([store, _]: Stores) {
    let hub = start(store).await;
    let admin = hub.admin();
    let data = |value: &str| [("a".to_owned(), value.to_owned())].into_iter().collect::<buffa::Map<_, _>>();
    let config = |value: &str| v1::Config { meta: shop("app").into(), data: data(value), ..Default::default() };
    admin
        .configs
        .create_config(v1::CreateConfigRequest { config: config("1").into(), ..Default::default() })
        .await
        .unwrap();
    for i in 2..=12 {
        admin.configs.update_config(config(&i.to_string())).await.unwrap();
        admin.configs.update_config(config(&i.to_string())).await.unwrap();
    }
    let shown = admin.configs.get_config(get("shop", "app")).await.unwrap().into_owned();
    assert_eq!(shown.history.iter().map(|r| r.version).collect::<Vec<_>>(), (3..=12).collect::<Vec<_>>());
    for (version, want) in [(0, Ok(("11", 13))), (4, Ok(("4", 14))), (42, Err(ErrorCode::NotFound))] {
        let request =
            v1::RollbackConfigRequest { namespace: "shop".into(), name: "app".into(), version, ..Default::default() };
        let back = admin.configs.rollback_config(request).await.map(|c| c.into_owned());
        let back = back.as_ref().map(|c| (c.data["a"].as_str(), c.history.last().unwrap().version));
        assert_eq!(back.map_err(|e| e.code), want, "version {version}");
    }

    let secret = |value: &str| {
        let data = [("a".to_owned(), value.as_bytes().to_vec()), ("b".to_owned(), b"same".to_vec())];
        v1::Secret { meta: shop("db").into(), data: data.into_iter().collect(), ..Default::default() }
    };
    admin
        .secrets
        .create_secret(v1::CreateSecretRequest { secret: secret("old").into(), ..Default::default() })
        .await
        .unwrap();
    admin.secrets.update_secret(secret("new")).await.unwrap();
    let shown = admin.secrets.update_secret(secret("new")).await.unwrap().into_owned();
    assert_eq!((shown.history.len(), shown.data["a"].as_slice()), (2, &b"new"[..]));
    assert!(shown.history.iter().flat_map(|r| r.data.values()).all(Vec::is_empty), "old values are not shown");
    let request = v1::RollbackSecretRequest { namespace: "shop".into(), name: "db".into(), ..Default::default() };
    let back = admin.secrets.rollback_secret(request).await.unwrap().into_owned();
    assert_eq!((back.data["a"].as_slice(), back.data["b"].as_slice()), (&b"old"[..], &b"same"[..]));

    // An object from before there were versions.
    let old = v1::Config { data: data("before"), ..config("") };
    let old = v1::Config { meta: shop("old").into(), ..old };
    hub.table().create(old.clone(), "").await.unwrap();
    let updated = admin.configs.update_config(v1::Config { data: data("after"), ..old }).await.unwrap().into_owned();
    let values: Vec<_> = updated.history.iter().map(|r| (r.version, r.data["a"].as_str())).collect();
    assert_eq!(values, [(1, "before"), (2, "after")]);
}

pub(super) async fn roles_never_give_more_rights([store, _]: Stores) {
    let hub = start(store).await;
    let admin = hub.admin();
    create_role(&admin, "powerful", &["admin"]).await;
    create_role(&admin, "db-operator", &["objects/postgres:write", "workloads:write", "secrets:write"]).await;
    create_role(&admin, "kind-author", &["kinds:write", "workloads:write"]).await;
    // Everything a deployer has, but only in this namespace.
    let user = hub.client(&hub.user("dee", "deployer", "shop").await);

    let denied = Some(ErrorCode::PermissionDenied);
    assert_eq!(code(create_deployment(&user, deployment("a", "x", "powerful")).await), denied);
    assert_eq!(code(create_deployment(&user, deployment("a", "x", "none")).await), Some(ErrorCode::InvalidArgument));
    create_deployment(&user, deployment("a", "x", "db-operator")).await.unwrap();
    create_deployment(&admin, deployment("b", "x", "powerful")).await.unwrap();

    // Changing what runs with the role needs the rights, scaling does not.
    let stored = async || admin.deployments.get_deployment(get("shop", "b")).await.unwrap().into_owned();
    let update = async |d: v1::Deployment| code(user.deployments.update_deployment(d).await);
    assert_eq!(update(deployment("b", "evil", "powerful")).await, denied);
    assert_eq!(update(v1::Deployment { replicas: 3, ..stored().await }).await, None);
    assert_eq!(update(deployment("a", "x", "powerful")).await, denied);
    admin.deployments.update_deployment(deployment("b", "y", "")).await.unwrap();
    let rollback = v1::RollbackDeploymentRequest { namespace: "shop".into(), name: "b".into(), ..Default::default() };
    assert_eq!(code(user.deployments.rollback_deployment(rollback).await), denied, "back to the role");

    // The other workloads and Apply.
    let spec = deployment("a", "x", "powerful").template.spec.clone();
    let template = v1::Template { spec: spec.clone(), ..Default::default() };
    let job = v1::JobSpec { template: template.clone().into(), ..Default::default() };
    let object = create_kind(&admin, postgres("")).await.map(|_| mydb(&[("version", "17")])).unwrap();
    create_object(&user, object).await.unwrap();
    let meta = v1::Meta { owner: "postgres/mydb".into(), ..shop("c") };
    for workload in [
        resource(v1::Container { meta: meta.clone().into(), spec, ..Default::default() }),
        resource(v1::DaemonSet { meta: meta.clone().into(), template: template.into(), ..Default::default() }),
        resource(v1::Job { meta: meta.clone().into(), spec: job.clone().into(), ..Default::default() }),
        resource(v1::CronJob {
            meta: meta.clone().into(),
            schedule: "* * * * *".into(),
            job: job.into(),
            ..Default::default()
        }),
        resource(v1::Deployment { meta: meta.into(), ..deployment("c", "x", "powerful") }),
    ] {
        let request = v1::ApplyRequest { resource: Some(workload.clone()).into(), ..Default::default() };
        assert_eq!(code(user.objects.apply(request).await), denied, "{workload:?}");
    }

    // The Hub does what templates say with all rights, so their author needs
    // them, and whoever chooses the values the ones of the role.
    let author = hub.client(&hub.user("kim", "kind-author", "").await);
    let template =
        |role: &str| format!("- deployment: {{template: {{spec: {{image: '{{{{ version }}}}', role: {role}}}}}}}");
    let kind = |name: &str, template: &str| v1::CustomKind { meta: named(name).into(), ..postgres(template) };
    assert_eq!(code(create_kind(&author, kind("a", &template("powerful"))).await), denied);
    assert_eq!(code(create_kind(&author, kind("a", TEMPLATE)).await), denied, "no right to write Secrets");
    create_kind(&admin, kind("a", &template("powerful"))).await.unwrap();
    let object = v1::CustomObject { kind: "a".into(), ..mydb(&[("version", "evil")]) };
    assert_eq!(code(create_object(&user, object.clone()).await), denied);
    create_object(&admin, object).await.unwrap();

    // Credentials of other workloads cannot be mounted.
    let mut spy = deployment("spy", "x", "");
    let source = v1::KeyRef { name: "identity.deployment.b".into(), ..Default::default() };
    let mount = v1::Mount {
        path: "/x".into(),
        source: Some(v1::__buffa::oneof::mount::Source::Secret(source.into())),
        ..Default::default()
    };
    spy.template.get_or_insert_default().spec.get_or_insert_default().mounts = vec![mount];
    assert_eq!(code(create_deployment(&user, spy).await), Some(ErrorCode::InvalidArgument));
}

pub(super) async fn workload_identity([store, _]: Stores) {
    let hub = start(store).await;
    let admin = hub.admin();
    create_role(&admin, "operator", &["configs:write"]).await;
    create_deployment(&admin, deployment("op", "x", "operator")).await.unwrap();
    create_deployment(&admin, deployment("plain", "x", "")).await.unwrap();
    let cluster = v1::Cluster { meta: named("us").into(), ..Default::default() };
    let request = v1::CreateClusterRequest { cluster: cluster.into(), ..Default::default() };
    admin.clusters.create_cluster(request).await.unwrap();
    let (eu, us) = (hub.hub.cluster_key("eu").await.unwrap(), hub.hub.cluster_key("us").await.unwrap());

    let now = SystemTime::now();
    let hour = Duration::from_secs(3600);
    let token =
        |key: &[u8], name: &str, cluster: &str, at| atellar_auth::identity_token(key, "shop", name, cluster, at);
    let valid = token(&eu, "deployment/op", "eu", now);
    let list = async |credential: &str, namespace: &str| {
        let request = v1::ListRequest { namespace: namespace.into(), ..Default::default() };
        code(hub.client(credential).configs.list_configs(request).await)
    };
    let (invalid, denied) = (Some(ErrorCode::Unauthenticated), Some(ErrorCode::PermissionDenied));
    for (name, credential, namespace, want) in [
        ("its namespace", valid.clone(), "shop", None),
        ("another namespace", valid.clone(), SYSTEM_NAMESPACE, denied),
        ("no role", token(&eu, "deployment/plain", "eu", now), "shop", denied),
        ("no such workload", token(&eu, "deployment/gone", "eu", now), "shop", denied),
        ("no such kind", token(&eu, "node/op", "eu", now), "shop", denied),
        ("expired", token(&eu, "deployment/op", "eu", now - 3 * hour), "shop", invalid),
        ("another cluster's key", token(&us, "deployment/op", "eu", now), "shop", invalid),
        ("another cluster", token(&us, "deployment/op", "us", now), "shop", denied),
        ("an unknown cluster", token(b"", "deployment/op", "ap", now), "shop", invalid),
        ("a system workload", atellar_auth::workload_token(&eu, "dns", "eu", now), "shop", invalid),
        ("a node", atellar_auth::sign(&eu, SubjectType::Node, "a/b", "eu", now), "shop", invalid),
    ] {
        assert_eq!(list(&credential, namespace).await, want, "{name}");
    }

    // What a Manager reports about a Job gives no rights, its CronJob does.
    let spec = deployment("x", "x", "operator").template.spec.clone();
    let template = v1::Template { spec, ..Default::default() };
    let job = v1::JobSpec { template: template.into(), ..Default::default() };
    let status = v1::CronJobStatus { cluster: "eu".into(), ..Default::default() };
    let cron_job =
        v1::CronJob { meta: shop("tick").into(), job: job.clone().into(), status: status.into(), ..Default::default() };
    hub.table().create(cron_job, "").await.unwrap();
    for (name, owner, want) in [("tick-1", "cronjob/tick", None), ("tick-2", "cronjob/gone", denied)] {
        let status = v1::JobStatus { cluster: "eu".into(), ..Default::default() };
        let job = v1::Job {
            meta: shop(name).into(),
            spec: job.clone().into(),
            owner: owner.into(),
            status: status.into(),
            ..Default::default()
        };
        hub.table().create(job, "").await.unwrap();
        assert_eq!(list(&token(&eu, &format!("job/{name}"), "eu", now), "shop").await, want, "{name}");
    }

    let operator = hub.client(&valid);
    let config = v1::Config { meta: shop("made").into(), ..Default::default() };
    let request = v1::CreateConfigRequest { config: config.into(), ..Default::default() };
    operator.configs.create_config(request).await.unwrap();
    let audit = admin.audit.list_audit(v1::ListAuditRequest::default()).await.unwrap().into_owned();
    let subject = &audit.items[0].subject;
    assert_eq!((subject.r#type.as_str(), subject.name.as_str()), ("workload", "shop/deployment/op"));
    assert_eq!(
        code(operator.api_keys.renew_api_key(v1::RenewApiKeyRequest::default()).await),
        Some(ErrorCode::FailedPrecondition)
    );

    // The rights follow the role and end with the workload.
    let role = v1::Role { meta: named("operator").into(), scopes: strings(&["configs:read"]), ..Default::default() };
    admin.roles.update_role(role).await.unwrap();
    assert_eq!(code(operator.configs.delete_config(delete("shop", "made")).await), denied);
    admin.deployments.delete_deployment(delete("shop", "op")).await.unwrap();
    assert_eq!(list(&valid, "shop").await, denied);
}
