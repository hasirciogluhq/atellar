use anyhow::Result;
use atellar_api::v1;
use clap::Subcommand;

use crate::Env;
use crate::clusters::Label;
use crate::kinds::{self, kind};
use crate::print::{age, enum_name};

kind!(Node: "nodes", Verb, nodes {
    list_nodes, watch_nodes, get get_node, update update_node, delete delete_node
}, |n| {
    "NAME": n.meta.name,
    "CLUSTER": n.cluster,
    "STATE": enum_name(n.status.state) + if n.unschedulable { ",cordoned" } else { "" },
    "BACKBONE": n.status.backbone_ip,
    "PUBLIC": n.status.public_ip,
    "ADDRESSES": n.status.addresses.join(","),
    "VERSION": n.status.agent_version,
    "AGE": age(&n.meta),
});

#[derive(Subcommand)]
pub enum Verb {
    Label(Label),
    /// Stop placing new containers on a node
    Cordon {
        name: String,
    },
    /// Allow placing containers on a node again
    Uncordon {
        name: String,
    },
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let (name, unschedulable) = match self {
            Verb::Label(label) => return label.run::<v1::Node>(env).await,
            Verb::Cordon { name } => (name, true),
            Verb::Uncordon { name } => (name, false),
        };
        env.update("", &name, |n: &mut v1::Node| {
            n.unschedulable = unschedulable;
            Ok(())
        })
        .await
    }
}
