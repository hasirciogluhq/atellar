use anyhow::Result;
use atellar_api::v1;
use clap::Subcommand;

use crate::Env;
use crate::kinds::{self, kind};
use crate::print::{age, enum_name, yes_no};
use crate::spec::{self, Labels, List, optional_enum, parse_enum, parse_public_port, public_ports};

kind!(Namespace: "namespaces", Verb, namespaces {
    list_namespaces, watch_namespaces, get get_namespace, update update_namespace, delete delete_namespace
}, |n| {
    "NAME": n.meta.name,
    "ID": n.namespace_id,
    "TYPE": enum_name(n.network_type),
    "EGRESS": yes_no(n.internet_egress),
    "RUNTIME": enum_name(n.runtime_class),
    "PUBLIC PORTS": public_ports(&n.public_ports),
    "AGE": age(&n.meta),
});

#[derive(Subcommand)]
pub enum Verb {
    /// Create a namespace
    Create {
        name: String,
        /// network type: default (shared, policies apply) or private (own routing domain)
        #[arg(long, default_value = "default", value_parser = parse_enum::<v1::NetworkType>)]
        r#type: v1::NetworkType,
        /// Private only, required: one IPv4 and one IPv6 container CIDR
        #[arg(long, value_parser = spec::list)]
        cidr: Vec<List>,
        /// Private only, required: one IPv4 and one IPv6 Service CIDR
        #[arg(long, value_parser = spec::list)]
        service_cidr: Vec<List>,
        /// allow internet egress
        #[arg(long, default_value_t = true)]
        egress: bool,
        /// runc or gvisor (default runc)
        #[arg(long, value_parser = optional_enum::<v1::RuntimeClass>)]
        runtime_class: v1::RuntimeClass,
        /// PORT[/udp] or FIRST-LAST[/udp] that its containers may open to the public
        /// (repeatable, administrators only)
        #[arg(long, value_parser = parse_public_port)]
        public_port: Vec<v1::PublicPort>,
        /// labels k=v
        #[arg(long, value_parser = spec::labels)]
        label: Vec<Labels>,
    },
    /// Set the ports that the containers of a namespace may open to the public (administrators only)
    AllowPorts {
        name: String,
        /// PORT[/udp] or FIRST-LAST[/udp]; replaces the earlier ones, without any the namespace may open none
        #[arg(value_name = "PORT", value_parser = parse_public_port)]
        ports: Vec<v1::PublicPort>,
    },
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        match self {
            Verb::Create {
                name,
                r#type,
                cidr,
                service_cidr,
                egress,
                runtime_class,
                public_port: public_ports,
                label,
            } => {
                let namespace = v1::Namespace {
                    meta: v1::Meta { name, labels: spec::merge(label), ..Default::default() }.into(),
                    network_type: r#type.into(),
                    cidrs: cidr.concat(),
                    service_cidrs: service_cidr.concat(),
                    internet_egress: egress,
                    runtime_class: runtime_class.into(),
                    public_ports,
                    ..Default::default()
                };
                let req = v1::CreateNamespaceRequest { namespace: namespace.into(), ..Default::default() };
                let created = env.hub().await?.namespaces.create_namespace(req).await?;
                env.print(&[created.into_owned()])
            }
            Verb::AllowPorts { name, ports } => {
                env.update("", &name, |n: &mut v1::Namespace| {
                    n.public_ports.clone_from(&ports);
                    Ok(())
                })
                .await
            }
        }
    }
}
