use anyhow::Result;
use atellar_api::v1;
use clap::Subcommand;

use crate::Env;
use crate::kinds::{self, Namespace, kind};
use crate::print::age;
use crate::spec::{Spec, public_ports};

kind!(DaemonSet: namespaced "daemonsets", Verb, daemon_sets {
    list_daemon_sets, watch_daemon_sets, get get_daemon_set, delete delete_daemon_set
}, |d| {
    "NAMESPACE": d.meta.namespace,
    "NAME": d.meta.name,
    "READY": format!("{}/{}", d.status.ready, d.status.desired),
    "CLUSTERS": d.status.clusters.join(","),
    "PUBLIC": d.status.public_addresses.join(","),
    "PORTS": public_ports(&d.template.spec.public_ports),
    "IMAGE": d.template.spec.image,
    "AGE": age(&d.meta),
});

#[derive(Subcommand)]
pub enum Verb {
    /// Run one container on every matching node
    Create {
        name: String,
        #[command(flatten)]
        ns: Namespace,
        #[command(flatten)]
        spec: Box<Spec>,
    },
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let Verb::Create { name, ns, spec } = self;
        let (template, placement) = spec.template()?;
        let daemon_set = v1::DaemonSet {
            meta: ns.meta(name).into(),
            template: template.into(),
            placement: placement.into(),
            ..Default::default()
        };
        let req = v1::CreateDaemonSetRequest { daemon_set: daemon_set.into(), ..Default::default() };
        let created = env.hub().await?.daemon_sets.create_daemon_set(req).await?;
        env.print(&[created.into_owned()])
    }
}
