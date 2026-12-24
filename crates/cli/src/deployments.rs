use anyhow::Result;
use atellar_api::v1;
use clap::Subcommand;

use crate::Env;
use crate::kinds::{self, Namespace, kind};
use crate::print::age;
use crate::spec::Spec;

kind!(Deployment: namespaced "deployments", Verb, deployments {
    list_deployments, watch_deployments, get get_deployment, update update_deployment, delete delete_deployment
}, |d| {
    "NAMESPACE": d.meta.namespace,
    "NAME": d.meta.name,
    "READY": format!("{}/{}", d.status.ready_replicas, d.replicas),
    "UPDATED": d.status.updated_replicas,
    "REVISION": d.status.revision,
    "CLUSTER": d.status.cluster,
    "IMAGE": d.template.spec.image,
    "AGE": age(&d.meta),
});

#[derive(Subcommand)]
pub enum Verb {
    /// Create a deployment
    Create {
        name: String,
        #[command(flatten)]
        ns: Namespace,
        #[command(flatten)]
        spec: Box<Spec>,
        /// number of containers
        #[arg(long, default_value_t = 1)]
        replicas: i32,
        /// extra containers allowed during a rolling update
        #[arg(long, default_value_t = 1)]
        max_surge: i32,
        /// containers allowed to be unready during a rolling update
        #[arg(long, default_value_t = 0)]
        max_unavailable: i32,
    },
    /// Change the number of containers
    Scale {
        name: String,
        replicas: i32,
        #[command(flatten)]
        ns: Namespace,
    },
    /// Roll out a new image
    SetImage {
        name: String,
        image: String,
        #[command(flatten)]
        ns: Namespace,
    },
    /// Roll back to an earlier revision (default: the previous one)
    Rollback {
        name: String,
        #[command(flatten)]
        ns: Namespace,
        /// revision to roll back to
        #[arg(long, default_value_t = 0)]
        revision: i64,
    },
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        match self {
            Verb::Create { name, ns, spec, replicas, max_surge, max_unavailable } => {
                let (template, placement) = spec.template()?;
                let deployment = v1::Deployment {
                    meta: ns.meta(name).into(),
                    template: template.into(),
                    placement: placement.into(),
                    replicas,
                    max_surge,
                    max_unavailable,
                    ..Default::default()
                };
                let req = v1::CreateDeploymentRequest { deployment: deployment.into(), ..Default::default() };
                let created = env.hub().await?.deployments.create_deployment(req).await?;
                env.print(&[created.into_owned()])
            }
            Verb::Scale { name, replicas, ns } => {
                env.update(&ns.namespace, &name, |d: &mut v1::Deployment| {
                    d.replicas = replicas;
                    Ok(())
                })
                .await
            }
            Verb::SetImage { name, image, ns } => {
                env.update(&ns.namespace, &name, |d: &mut v1::Deployment| {
                    d.template.get_or_insert_default().spec.get_or_insert_default().image.clone_from(&image);
                    Ok(())
                })
                .await
            }
            Verb::Rollback { name, ns, revision } => {
                let req =
                    v1::RollbackDeploymentRequest { namespace: ns.namespace, name, revision, ..Default::default() };
                let deployment = env.hub().await?.deployments.rollback_deployment(req).await?;
                env.print(&[deployment.into_owned()])
            }
        }
    }
}
