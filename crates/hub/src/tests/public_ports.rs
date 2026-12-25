use atellar_api::v1::{NodeState, Protocol};

use super::custom_kinds::create_role;
use super::*;

fn port(port: i32, end_port: i32, protocol: Protocol) -> v1::PublicPort {
    v1::PublicPort { port, end_port, protocol: protocol.into(), ..Default::default() }
}

fn proxy(name: &str, ports: &[v1::PublicPort]) -> v1::Deployment {
    let spec = v1::ContainerSpec { image: "proxy".into(), public_ports: ports.into(), ..Default::default() };
    v1::Deployment {
        meta: v1::Meta { namespace: "platform".into(), ..named(name) }.into(),
        template: v1::Template { spec: spec.into(), ..Default::default() }.into(),
        replicas: 1,
        ..Default::default()
    }
}

async fn create(client: &Client, deployment: v1::Deployment) -> Result<v1::Deployment, ConnectError> {
    let request = v1::CreateDeploymentRequest { deployment: deployment.into(), ..Default::default() };
    Ok(client.deployments.create_deployment(request).await?.into_owned())
}

/// Who may write namespaces does not decide which ports they open, and nobody
/// opens others.
pub(super) async fn public_ports([store, _]: Stores) {
    let hub = TestHub::start_on(store).await;
    for (cluster, public) in [("big", ""), ("edge", "true"), ("natted", "true")] {
        let status = v1::ClusterStatus { connected: true, ..Default::default() }.into();
        hub.table()
            .create(v1::Cluster { meta: named(cluster).into(), status, ..Default::default() }, "")
            .await
            .unwrap();
        let cpu_millis = if cluster == "edge" { 1000 } else { 64_000 };
        let public_ip = if cluster == "natted" { "" } else { "192.0.2.1" };
        let labels = [(v1::Node::PUBLIC_LABEL.to_owned(), public.to_owned())].into_iter().collect();
        let node = v1::Node {
            meta: v1::Meta { labels, ..named(&format!("{cluster}-1")) }.into(),
            cluster: cluster.into(),
            status: v1::NodeStatus {
                state: NodeState::Ready.into(),
                public_ip: public_ip.into(),
                capacity: v1::NodeResources { cpu_millis, ..Default::default() }.into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };
        hub.table().create(node, "").await.unwrap();
    }
    let admin = hub.admin();
    create_role(&admin, "tenants", &["namespaces:write", "workloads:write"]).await;
    let tenants = hub.client(&hub.user("ann", "tenants", "").await);

    let (denied, invalid) = (Some(ErrorCode::PermissionDenied), Some(ErrorCode::InvalidArgument));
    let http = port(80, 0, Protocol::Tcp);
    let platform = |ports: &[v1::PublicPort]| v1::Namespace {
        meta: named("platform").into(),
        public_ports: ports.into(),
        ..Default::default()
    };
    assert_eq!(code(create_namespace(&tenants, platform(std::slice::from_ref(&http))).await), denied);
    let created = create_namespace(&tenants, platform(&[])).await.unwrap();
    assert_eq!(code(create(&admin, proxy("web", std::slice::from_ref(&http))).await), denied, "none by default");

    let allow = async |client: &Client, ports: &[v1::PublicPort]| {
        let mut ns = client.namespaces.get_namespace(get("", "platform")).await.unwrap().into_owned();
        ns.public_ports = ports.into();
        client.namespaces.update_namespace(ns).await.map(|ns| ns.into_owned())
    };
    let range = port(20000, 20999, Protocol::Udp);
    assert_eq!(code(allow(&tenants, std::slice::from_ref(&http)).await), denied);
    let remapped = v1::PublicPort { target_port: 8080, ..http.clone() };
    assert_eq!(code(allow(&admin, std::slice::from_ref(&remapped)).await), invalid);
    let allowed = allow(&admin, &[http.clone(), range.clone()]).await.unwrap();
    assert_eq!((allowed.namespace_id, allowed.public_ports.len()), (created.namespace_id, 2));
    // The others may still write the rest.
    allow(&tenants, &[http.clone(), range.clone()]).await.unwrap();

    for (name, ports, want) in [
        ("web", vec![remapped, range.clone()], None),
        ("part", vec![port(20100, 20200, Protocol::Udp)], None),
        ("other", vec![port(443, 0, Protocol::Tcp)], denied),
        ("udp", vec![port(80, 0, Protocol::Udp)], denied),
        ("more", vec![port(20900, 21000, Protocol::Udp)], denied),
        ("ssh", vec![port(22, 0, Protocol::Tcp)], invalid),
    ] {
        let created = create(&tenants, proxy(name, &ports)).await;
        assert_eq!(code(created.clone()), want, "{name}");
        // Not the bigger cluster, which has no node for it.
        assert!(created.is_err() || created.unwrap().status.cluster == "edge", "{name}");
    }
    assert_eq!(create(&tenants, proxy("inside", &[])).await.unwrap().status.cluster, "big");

    // What runs goes on when a port is taken back, but nothing new opens it.
    let web = admin.deployments.get_deployment(v1::GetRequest { namespace: "platform".into(), ..get("", "web") });
    let mut web = web.await.unwrap().into_owned();
    web.template.get_or_insert_default().spec.get_or_insert_default().public_ports.truncate(1);
    let web = tenants.deployments.update_deployment(web).await.unwrap().into_owned();
    allow(&admin, &[http]).await.unwrap();
    let scaled = v1::Deployment { replicas: 2, ..web };
    tenants.deployments.update_deployment(scaled).await.unwrap();
    let back = v1::RollbackDeploymentRequest { namespace: "platform".into(), name: "web".into(), ..Default::default() };
    assert_eq!(code(tenants.deployments.rollback_deployment(back).await), denied);
}
