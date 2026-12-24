use anyhow::Result;
use atellar_api::v1;
use clap::Subcommand;

use crate::Env;
use crate::kinds::{self, kind};
use crate::print::{age, enum_name, yes_no};
use crate::spec::{self, Labels, List, optional_enum, parse_enum};

kind!(Namespace: "namespaces", Verb, namespaces {
    list_namespaces, watch_namespaces, get get_namespace, delete delete_namespace
}, |n| {
    "NAME": n.meta.name,
    "ID": n.namespace_id,
    "TYPE": enum_name(n.network_type),
    "EGRESS": yes_no(n.internet_egress),
    "RUNTIME": enum_name(n.runtime_class),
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
        /// labels k=v
        #[arg(long, value_parser = spec::labels)]
        label: Vec<Labels>,
    },
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let Verb::Create { name, r#type, cidr, service_cidr, egress, runtime_class, label } = self;
        let namespace = v1::Namespace {
            meta: v1::Meta { name, labels: spec::merge(label), ..Default::default() }.into(),
            network_type: r#type.into(),
            cidrs: cidr.concat(),
            service_cidrs: service_cidr.concat(),
            internet_egress: egress,
            runtime_class: runtime_class.into(),
            ..Default::default()
        };
        let req = v1::CreateNamespaceRequest { namespace: namespace.into(), ..Default::default() };
        let created = env.hub().await?.namespaces.create_namespace(req).await?;
        env.print(&[created.into_owned()])
    }
}
