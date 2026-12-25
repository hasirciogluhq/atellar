use std::net::IpAddr;

use atellar_api::v1;
use atellar_store::matches;
use ipnet::IpNet;

use super::jobs::run;
use super::{from_template, owner, split_owner};
use crate::view::{Hub, named};

/// The container a node reports to a Manager that lost its state, as the Manager
/// made it. A node is trusted with what runs on it and not with what it says
/// about that: `None` unless the Hub has a workload that makes exactly this
/// container, also for this node, and the addresses are of its namespace.
/// Otherwise a node could name the Secrets, the identity and the addresses of
/// others as its own.
pub fn adopt(cluster: &str, hub: &Hub<'_>, node: &v1::Node, reported: &v1::Container) -> Option<v1::Container> {
    let (namespace, name) = named(&reported.meta);
    let same = |c: &v1::Container| c.spec == reported.spec && c.meta.labels == reported.meta.labels;
    let mut container = match split_owner(&reported.owner) {
        ("", "") => {
            let c = hub.containers.iter().find(|c| named(&c.meta) == (namespace, name) && same(c))?;
            (c.status.node == node.meta.name).then(|| v1::Container::clone(c))?
        }
        ("deployment", of) => {
            let d = hub.deployments.iter().find(|d| named(&d.meta) == (namespace, of))?;
            let made = |r: &v1::DeploymentRevision| v1::Container {
                revision: reported.revision.clone(),
                ..from_template(namespace, owner("deployment", of), &r.template, &d.placement)
            };
            let revisions = d.history.iter().filter(|r| reported.revision.starts_with(&r.hash));
            revisions.map(made).find(same)?
        }
        ("daemonset", of) => {
            let ds = hub.daemon_sets.iter().find(|ds| named(&ds.meta) == (namespace, of))?;
            let c = from_template(namespace, owner("daemonset", of), &ds.template, &ds.placement);
            Some(v1::Container { failure_policy: v1::FailurePolicy::Stay.into(), ..c }).filter(same)?
        }
        ("job", of) => Some(run(hub.jobs.iter().find(|j| named(&j.meta) == (namespace, of))?)).filter(same)?,
        _ => return None,
    };
    if !matches(&container.placement.node_selector, &node.meta.labels) {
        return None;
    }
    let id = hub.namespaces.get(namespace)?.namespace_id;
    let own = |address: &str| {
        let address: Option<IpAddr> = address.parse().ok();
        let blocks = hub.blocks.iter().filter(|b| b.cluster == cluster && b.namespace_id == id);
        address.is_some_and(|a| blocks.filter_map(|b| b.cidr.parse::<IpNet>().ok()).any(|cidr| cidr.contains(&a)))
    };
    let mut status = v1::ContainerStatus::clone(&reported.status);
    if container.spec.host_network {
        (status.ipv4, status.ipv6) = Default::default();
    } else if !own(&status.ipv4) || !own(&status.ipv6) {
        return None;
    }
    // The Manager gives new ones.
    (status.alias_ipv4, status.alias_ipv6) = Default::default();
    cluster.clone_into(&mut status.cluster);
    node.meta.name.clone_into(&mut status.node);
    let labels = std::mem::take(&mut container.meta.get_or_insert_default().labels);
    container.meta = v1::Meta { labels, ..crate::feeds::identity(&reported.meta) }.into();
    container.status = status.into();
    Some(container)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use atellar_api::v1::__buffa::oneof::mount;
    use atellar_api::{ResourceKind, resource};

    use super::*;

    fn meta(namespace: &str, name: &str) -> v1::Meta {
        v1::Meta { namespace: namespace.into(), name: name.into(), ..Default::default() }
    }

    fn template(image: &str) -> v1::Template {
        let labels = [("app".to_owned(), image.to_owned())].into_iter().collect();
        let spec = v1::ContainerSpec { image: image.into(), ..Default::default() };
        v1::Template { labels, spec: spec.into(), ..Default::default() }
    }

    fn hub() -> Vec<Arc<v1::Resource>> {
        let placement = |key: &str| v1::Placement {
            node_selector: [(key.to_owned(), "true".to_owned())].into_iter().collect(),
            ..Default::default()
        };
        let block = |cluster: &str, id, cidr: &str| v1::IPBlock {
            cluster: cluster.into(),
            namespace_id: id,
            cidr: cidr.into(),
            ..Default::default()
        };
        let old = v1::DeploymentRevision { hash: "r1".into(), template: template("v1").into(), ..Default::default() };
        let new = v1::DeploymentRevision { hash: "r2".into(), template: template("v2").into(), ..Default::default() };
        let job = v1::JobSpec { template: template("batch").into(), ..Default::default() };
        let alone = v1::Container {
            meta: meta("web", "alone").into(),
            spec: template("alone").spec,
            status: v1::ContainerStatus { node: "n1".into(), ..Default::default() }.into(),
            ..Default::default()
        };
        let resources: Vec<ResourceKind> = vec![
            v1::Namespace { meta: meta("", "web").into(), namespace_id: 1, ..Default::default() }.into(),
            v1::Namespace { meta: meta("", "atellar-system").into(), namespace_id: 2, ..Default::default() }.into(),
            block("eu", 1, "10.1.0.0/24").into(),
            block("eu", 1, "fd00:1::/112").into(),
            block("us", 1, "10.1.1.0/24").into(),
            block("eu", 2, "10.2.0.0/24").into(),
            block("eu", 2, "fd00:2::/112").into(),
            v1::Deployment {
                meta: meta("web", "api").into(),
                template: template("v2").into(),
                history: vec![old, new],
                ..Default::default()
            }
            .into(),
            v1::DaemonSet {
                meta: meta("atellar-system", "ingress").into(),
                template: template("ingress").into(),
                placement: placement("ingress").into(),
                ..Default::default()
            }
            .into(),
            v1::Job { meta: meta("web", "batch").into(), spec: job.into(), ..Default::default() }.into(),
            alone.into(),
        ];
        resources.into_iter().map(|r| resource(r).into()).collect()
    }

    fn reported(namespace: &str, name: &str, owner: &str, image: &str) -> v1::Container {
        let subnet = if namespace == "web" { 1 } else { 2 };
        let template = template(image);
        v1::Container {
            meta: v1::Meta { labels: template.labels.clone(), ..meta(namespace, name) }.into(),
            spec: template.spec,
            owner: owner.into(),
            status: v1::ContainerStatus {
                node: "someone else".into(),
                ipv4: format!("10.{subnet}.0.5"),
                ipv6: format!("fd00:{subnet}::5"),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }
    }

    #[test]
    fn only_what_the_hub_knows() {
        let api = |revision: &str, image| v1::Container {
            revision: revision.into(),
            ..reported("web", "api-1", "deployment/api", image)
        };
        let with = |mut c: v1::Container, f: fn(&mut v1::Container)| {
            f(&mut c);
            c
        };
        let ingress = reported("atellar-system", "ingress-1", "daemonset/ingress", "ingress");
        let mut batch = reported("web", "batch-1", "job/batch", "batch");
        batch.spec.get_or_insert_default().restart_policy = v1::RestartPolicy::No.into();
        let mut alone = reported("web", "alone", "", "alone");
        alone.meta.get_or_insert_default().labels.clear();
        let address = |v4: &str| {
            let mut c = api("r2", "v2");
            c.status.get_or_insert_default().ipv4 = v4.into();
            c
        };
        let resources = hub();
        let hub = Hub::new(&resources);
        for (name, labels, container, adopted) in [
            ("current revision", &[][..], api("r2", "v2"), true),
            ("with values of a Secret", &[], api("r2-abc", "v2"), true),
            ("old revision", &[], api("r1", "v1"), true),
            ("another revision's image", &[], api("r2", "v1"), false),
            ("unknown revision", &[], api("", "v2"), false),
            ("DaemonSet on its node", &["ingress"], ingress.clone(), true),
            ("DaemonSet on another node", &[], ingress, false),
            ("Job", &[], batch, true),
            ("standalone", &[], alone.clone(), true),
            ("standalone, changed", &[], with(alone, |c| c.spec.get_or_insert_default().role = "admin".into()), false),
            ("standalone, unknown", &[], reported("web", "x", "", "alone"), false),
            ("unknown owner", &[], reported("web", "x", "deployment/x", "v2"), false),
            ("invented kind", &[], reported("web", "x", "operator/x", "v2"), false),
            (
                "a Secret it does not use",
                &[],
                with(api("r2", "v2"), |c| {
                    let secret = v1::KeyRef { name: "db".into(), ..Default::default() };
                    let source = Some(mount::Source::Secret(secret.into()));
                    let mount = v1::Mount { path: "/db".into(), source, ..Default::default() };
                    c.spec.get_or_insert_default().mounts.push(mount);
                }),
                false,
            ),
            (
                "labels of a Service",
                &[],
                with(api("r2", "v2"), |c| {
                    c.meta.get_or_insert_default().labels.insert("app".into(), "db".into());
                }),
                false,
            ),
            ("an address of the internet", &[], address("1.1.1.1"), false),
            ("an address of another namespace", &[], address("10.2.0.5"), false),
            ("an address of another cluster", &[], address("10.1.1.5"), false),
            ("no address", &[], address(""), false),
        ] {
            let labels = labels.iter().map(|l| (l.to_string(), "true".to_owned())).collect();
            let node = v1::Node { meta: v1::Meta { labels, ..meta("", "n1") }.into(), ..Default::default() };
            let got = adopt("eu", &hub, &node, &container);
            assert_eq!(got.is_some(), adopted, "{name}");
            let Some(got) = got else { continue };
            assert_eq!((got.status.cluster.as_str(), got.status.node.as_str()), ("eu", "n1"), "{name}");
            assert_eq!((&got.spec, &got.owner), (&container.spec, &container.owner), "{name}");
        }
    }
}
