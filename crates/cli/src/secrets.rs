use anyhow::Result;
use atellar_api::v1;
use clap::Subcommand;

use crate::Env;
use crate::configs::Data;
use crate::kinds::{self, Namespace, kind};
use crate::print::age;

kind!(Secret: namespaced "secrets", Verb, secrets {
    list_secrets, watch_secrets, get get_secret, delete delete_secret
}, |s| {
    "NAMESPACE": s.meta.namespace,
    "NAME": s.meta.name,
    "KEYS": s.data.len(),
    "AGE": age(&s.meta),
});

#[derive(Subcommand)]
pub enum Verb {
    /// Create a secret (encrypted in the Hub, only in memory on nodes)
    Create {
        name: String,
        #[command(flatten)]
        ns: Namespace,
        #[command(flatten)]
        data: Data,
    },
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let Verb::Create { name, ns, data } = self;
        let secret = v1::Secret { meta: ns.meta(name).into(), data: data.read()?, ..Default::default() };
        let req = v1::CreateSecretRequest { secret: secret.into(), ..Default::default() };
        let created = env.hub().await?.secrets.create_secret(req).await?;
        env.print(&[created.into_owned()])
    }
}
