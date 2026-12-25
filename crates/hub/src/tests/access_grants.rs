use std::collections::BTreeSet;

use atellar_api::v1::ServiceMode;

use super::custom_kinds::{create_kind, create_object, create_role};
use super::*;

fn at(namespace: &str, name: &str) -> v1::Meta {
    v1::Meta { namespace: namespace.into(), ..named(name) }
}

fn grant(namespace: &str, name: &str, from: &str, services: &[(&str, i32)]) -> v1::AccessGrant {
    let service =
        |&(service, port): &(&str, i32)| v1::GrantedService { service: service.into(), port, ..Default::default() };
    v1::AccessGrant {
        meta: at(namespace, name).into(),
        from_namespace: from.into(),
        services: services.iter().map(service).collect(),
        ..Default::default()
    }
}

async fn create(client: &Client, grant: v1::AccessGrant) -> Result<v1::AccessGrant, ConnectError> {
    let request = v1::CreateAccessGrantRequest { access_grant: grant.into(), ..Default::default() };
    Ok(client.access_grants.create_access_grant(request).await?.into_owned())
}

/// Creates a vip Service unless `mode` says otherwise.
async fn create_service(client: &Client, name: &str, mode: ServiceMode) {
    let service = v1::Service {
        meta: at("cust", name).into(),
        mode: mode.into(),
        selector: [("app".to_owned(), name.to_owned())].into_iter().collect(),
        ports: vec![v1::ServicePort { port: 80, ..Default::default() }],
        ..Default::default()
    };
    let request = v1::CreateServiceRequest { service: service.into(), ..Default::default() };
    client.services.create_service(request).await.unwrap();
}

pub(super) async fn access_grants([store, _]: Stores) {
    let hub = TestHub::start_on(store).await;
    let admin = hub.admin();
    for namespace in [private("cust", &["10.12.0.0/16", "fd12::/64"]), private("other", &["10.12.0.0/16", "fd12::/64"])]
    {
        create_namespace(&admin, namespace).await.unwrap();
    }
    for name in ["platform", "shop"] {
        create_namespace(&admin, v1::Namespace { meta: named(name).into(), ..Default::default() }).await.unwrap();
    }

    let invalid = Some(ErrorCode::InvalidArgument);
    for (name, grant, want) in [
        ("into a Default namespace", grant("shop", "a", "platform", &[("web", 0)]), invalid),
        ("from a Private namespace", grant("cust", "a", "other", &[("web", 0)]), invalid),
        ("from itself", grant("cust", "a", "cust", &[("web", 0)]), invalid),
        ("from nowhere", grant("cust", "a", "gone", &[("web", 0)]), invalid),
        ("without a source", grant("cust", "a", "", &[("web", 0)]), invalid),
        ("without services", grant("cust", "a", "platform", &[]), invalid),
        ("bad service", grant("cust", "a", "platform", &[("a/b", 0)]), invalid),
        ("bad port", grant("cust", "a", "platform", &[("web", 65536)]), invalid),
        ("fine", grant("cust", "a", "platform", &[("web", 0), ("late", 80), ("names", 0)]), None),
        ("same name", grant("cust", "a", "platform", &[("web", 0)]), Some(ErrorCode::AlreadyExists)),
    ] {
        assert_eq!(code(create(&admin, grant).await), want, "{name}");
    }
    let mut changed = admin.access_grants.get_access_grant(get("cust", "a")).await.unwrap().into_owned();
    changed.from_namespace = "other".into();
    assert_eq!(code(admin.access_grants.update_access_grant(changed).await), invalid);

    // A granted Service has an address in the Default domain, whichever of both
    // is there first.
    let address = async |name: &str| {
        let status = admin.services.get_service(get("cust", name)).await.unwrap().into_owned().status;
        (status.granted_ipv4.clone(), status.granted_ipv6.clone())
    };
    for (name, mode) in
        [("late", ServiceMode::Vip), ("names", ServiceMode::Dns), ("api", ServiceMode::Vip), ("idle", ServiceMode::Vip)]
    {
        create_service(&admin, name, mode).await;
    }
    create(&admin, grant("cust", "b", "shop", &[("api", 0)])).await.unwrap();
    let none = (String::new(), String::new());
    let (late, api) = (address("late").await, address("api").await);
    assert!(late != none && api != none && late != api, "{late:?} {api:?}");
    assert_eq!((address("names").await, address("idle").await), (none.clone(), none));
    let own = admin.services.get_service(get("cust", "late")).await.unwrap().into_owned().status.ipv4.clone();
    assert!(own.starts_with("10.13.0.") && !late.0.starts_with("10.13."), "{own} {late:?}");
    // It keeps the address when it is updated or named again.
    let service = admin.services.get_service(get("cust", "late")).await.unwrap().into_owned();
    admin.services.update_service(service).await.unwrap();
    create(&admin, grant("cust", "c", "shop", &[("late", 0)])).await.unwrap();
    assert_eq!(address("late").await, late);

    // Only their own right in the target namespace lets somebody create one.
    create_role(&admin, "gatekeeper", &["access_grants:write"]).await;
    create_role(&admin, "networker", &["network:write", "workloads:write"]).await;
    let denied = Some(ErrorCode::PermissionDenied);
    for (user, role, namespace, want) in [
        ("dee", "deployer", "cust", denied),
        ("nat", "networker", "cust", denied),
        ("sam", "gatekeeper", "platform", denied),
        ("gus", "gatekeeper", "cust", None),
        ("ada", "admin", "cust", None),
    ] {
        let client = hub.client(&hub.user(user, role, namespace).await);
        let got = code(create(&client, grant("cust", user, "platform", &[("web", 0)])).await);
        assert_eq!(got, want, "{role} in {namespace}");
    }
    let request = v1::ListAuditRequest { subject: "gus".into(), ..Default::default() };
    let audit = admin.audit.list_audit(request).await.unwrap().into_owned();
    assert_eq!(audit.items[0].action, "/atellar.v1.AccessGrantService/CreateAccessGrant");

    // A template gives no way around that.
    let template = "- access_grant: {from_namespace: platform, services: [{service: '{{ name }}'}]}";
    let kind = v1::CustomKind { meta: named("tenant").into(), template: template.into(), ..Default::default() };
    create_role(&admin, "author", &["kinds:write", "network:write"]).await;
    let author = hub.client(&hub.user("kim", "author", "").await);
    assert_eq!(code(create_kind(&author, kind.clone()).await), denied);
    create_kind(&admin, kind).await.unwrap();
    create_role(&admin, "operator", &["objects/tenant:write"]).await;
    let operator = hub.client(&hub.user("ola", "operator", "cust").await);
    let object =
        |name: &str| v1::CustomObject { meta: at("cust", name).into(), kind: "tenant".into(), ..Default::default() };
    assert_eq!(code(create_object(&operator, object("t")).await), denied);
    let gatekeeper = v1::RoleBinding {
        meta: named("ola-too").into(),
        subject_type: SubjectType::User.into(),
        subject: "ola".into(),
        role: "gatekeeper".into(),
        scope_namespace: "cust".into(),
        ..Default::default()
    };
    let request = v1::CreateRoleBindingRequest { role_binding: gatekeeper.into(), ..Default::default() };
    admin.role_bindings.create_role_binding(request).await.unwrap();
    create_object(&operator, object("t")).await.unwrap();
    let grants = hub.table::<v1::AccessGrant>();
    until("the grant of the template", async || grants.find("cust", "t").await.unwrap().is_some()).await;

    // A namespace of the same name starts without the rights of the deleted one.
    admin.namespaces.delete_namespace(delete("", "platform")).await.unwrap();
    until("its grants are gone", async || {
        let request = v1::ListRequest { namespace: "cust".into(), ..Default::default() };
        let left = admin.access_grants.list_access_grants(request).await.unwrap().into_owned().items;
        left.iter().map(|g| g.meta.name.as_str()).collect::<BTreeSet<_>>() == BTreeSet::from(["b", "c"])
    })
    .await;
}
