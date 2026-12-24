use std::path::Path;

use anyhow::{Context, Result};
use atellar_api::v1;
use clap::{Args, Subcommand};

use crate::Env;
use crate::kinds::{self, Namespace, kind};
use crate::print::age;

kind!(Config: namespaced "configs", Verb, configs {
    list_configs, watch_configs, get get_config, delete delete_config
}, |c| {
    "NAMESPACE": c.meta.namespace,
    "NAME": c.meta.name,
    "KEYS": c.data.len(),
    "AGE": age(&c.meta),
});

#[derive(Subcommand)]
pub enum Verb {
    /// Create a config (plain key/value data)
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
        let text = |(key, value)| {
            let value = String::from_utf8(value).with_context(|| format!("{key}: not text; use a secret"))?;
            Ok((key, value))
        };
        let data = data.read()?.into_iter().map(text).collect::<Result<_>>()?;
        let config = v1::Config { meta: ns.meta(name).into(), data, ..Default::default() };
        let req = v1::CreateConfigRequest { config: config.into(), ..Default::default() };
        let created = env.hub().await?.configs.create_config(req).await?;
        env.print(&[created.into_owned()])
    }
}

/// The data of a Config or Secret, from the command line and files.
#[derive(Args)]
pub struct Data {
    /// KEY=VALUE (repeatable)
    #[arg(long)]
    from_literal: Vec<String>,
    /// [KEY=]PATH, the key defaults to the file name (repeatable)
    #[arg(long)]
    from_file: Vec<String>,
}

impl Data {
    pub fn read(self) -> Result<buffa::Map<String, Vec<u8>>> {
        let mut data: buffa::Map<String, Vec<u8>> = Default::default();
        for literal in self.from_literal {
            let (key, value) =
                literal.split_once('=').with_context(|| format!("--from-literal {literal:?}: want KEY=VALUE"))?;
            data.insert(key.into(), value.into());
        }
        for file in self.from_file {
            let (key, path) = match file.split_once('=') {
                Some((key, path)) => (key.into(), path),
                None => (Path::new(&file).file_name().unwrap_or_default().to_string_lossy().into_owned(), &*file),
            };
            data.insert(key, std::fs::read(path).with_context(|| path.to_owned())?);
        }
        Ok(data)
    }
}
