use anyhow::Result;
use atellar_api::v1;
use clap::{Args, Subcommand};

use crate::Env;
use crate::kinds::{self, Kind, kind};
use crate::print::{age, yes_no};
use crate::spec::{self, Labels};

kind!(Cluster: "clusters", Verb, clusters {
    list_clusters, watch_clusters, get get_cluster, update update_cluster, delete delete_cluster
}, |c| {
    "NAME": c.meta.name,
    "CONNECTED": yes_no(c.status.connected),
    "NODES": c.status.nodes,
    "READY": c.status.ready_nodes,
    "VERSION": c.status.manager_version,
    "AGE": age(&c.meta),
});

#[derive(Subcommand)]
pub enum Verb {
    /// Create a cluster; its Manager joins with a manager join token
    Create {
        name: String,
        /// labels k=v used by cluster selectors
        #[arg(long, value_parser = spec::labels)]
        label: Vec<Labels>,
    },
    Label(Label),
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        match self {
            Verb::Create { name, label } => {
                let meta = v1::Meta { name, labels: spec::merge(label), ..Default::default() };
                let cluster = v1::Cluster { meta: meta.into(), ..Default::default() };
                let req = v1::CreateClusterRequest { cluster: cluster.into(), ..Default::default() };
                let created = env.hub().await?.clusters.create_cluster(req).await?;
                env.print(&[created.into_owned()])
            }
            Verb::Label(label) => label.run::<v1::Cluster>(env).await,
        }
    }
}

/// Set or remove labels
#[derive(Args)]
pub struct Label {
    name: String,
    /// k=v sets a label, k- removes it
    #[arg(required = true, value_name = "k=v|k-")]
    changes: Vec<String>,
}

impl Label {
    pub async fn run<K: Kind>(self, env: &mut Env<'_>) -> Result<()> {
        env.update("", &self.name, |object: &mut K| {
            let labels = &mut object.meta_mut().labels;
            for change in &self.changes {
                if let Some(key) = change.strip_suffix('-') {
                    labels.remove(key);
                } else {
                    labels.extend([spec::label(change)?]);
                }
            }
            Ok(())
        })
        .await
    }
}
