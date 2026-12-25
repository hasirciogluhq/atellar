use anyhow::Result;
use atellar_api::v1;
use clap::Subcommand;

use crate::kinds::{self, Namespace, kind};
use crate::print::{age, enum_name, yes_no};
use crate::spec::{Spec, optional_enum, public_ports};
use crate::{Env, until_stopped};

kind!(Container: namespaced "containers", Verb, containers {
    list_containers, watch_containers, get get_container, delete delete_container
}, |c| {
    "NAMESPACE": c.meta.namespace,
    "NAME": c.meta.name,
    "PHASE": enum_name(c.status.phase),
    "READY": yes_no(c.status.ready),
    "RESTARTS": c.status.restarts,
    "NODE": c.status.node,
    "IPV4": c.status.ipv4,
    "PUBLIC": c.status.public_addresses.join(","),
    "PORTS": public_ports(&c.spec.public_ports),
    "AGE": age(&c.meta),
});

#[derive(Subcommand)]
pub enum Verb {
    /// Create a standalone container
    Create {
        name: String,
        #[command(flatten)]
        ns: Namespace,
        #[command(flatten)]
        spec: Box<Spec>,
        /// when its node is lost: reschedule (default) or stay
        #[arg(long, value_parser = optional_enum::<v1::FailurePolicy>)]
        failure_policy: v1::FailurePolicy,
    },
    /// Print a container's output
    Logs {
        name: String,
        #[command(flatten)]
        ns: Namespace,
        /// keep printing new output
        #[arg(short, long)]
        follow: bool,
        /// only the last N lines (0 = all kept)
        #[arg(long, default_value_t = 0)]
        tail: i32,
    },
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        match self {
            Verb::Create { name, ns, spec, failure_policy } => {
                let (template, placement) = spec.template()?;
                let container = v1::Container {
                    meta: v1::Meta { labels: template.labels, ..ns.meta(name) }.into(),
                    spec: template.spec,
                    placement: placement.into(),
                    failure_policy: failure_policy.into(),
                    ..Default::default()
                };
                let req = v1::CreateContainerRequest { container: container.into(), ..Default::default() };
                let created = env.hub().await?.containers.create_container(req).await?;
                env.print(&[created.into_owned()])
            }
            Verb::Logs { name, ns, follow, tail } => {
                let req = v1::LogsRequest { namespace: ns.namespace, name, follow, tail, ..Default::default() };
                let hub = env.hub().await?;
                until_stopped(async {
                    let mut lines = hub.containers.logs(req).await?;
                    while let Some(line) = lines.message().await? {
                        writeln!(env.out, "{}", line.view().text)?;
                    }
                    Ok(())
                })
                .await
            }
        }
    }
}
