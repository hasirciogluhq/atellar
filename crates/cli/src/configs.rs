use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use atellar_api::{Timestamp, v1};
use atellar_client::Client;
use clap::{Args, Subcommand};
use connectrpc::{ConnectError, ErrorCode};
use serde::Serialize;

use crate::Env;
use crate::kinds::{self, Kind, Namespace, Row, kind, rewrite};
use crate::print::{DATE_TIME, age, local};
use crate::spec::label;

kind!(Config: namespaced "configs", Verb, configs {
    list_configs, watch_configs, get get_config, update update_config, delete delete_config
}, |c| {
    "NAMESPACE": c.meta.namespace,
    "NAME": c.meta.name,
    "KEYS": c.data.len(),
    "VERSION": c.history.last().map_or(0, |r| r.version),
    "AGE": age(&c.meta),
});

// Not a doc comment, which clap would show in the help.
// The own commands of Configs and Secrets.
#[derive(Subcommand)]
pub enum Verb {
    /// Set keys and keep the others; creates the object when it does not exist
    Set {
        name: String,
        #[command(flatten)]
        data: Data,
        #[command(flatten)]
        ns: Namespace,
    },
    /// Remove keys
    Unset {
        name: String,
        #[arg(required = true, value_name = "KEY")]
        keys: Vec<String>,
        #[command(flatten)]
        ns: Namespace,
    },
    /// List the kept versions, the current one last
    History {
        name: String,
        #[command(flatten)]
        ns: Namespace,
    },
    /// Make the data of an earlier version current again (default: the previous one)
    Rollback {
        name: String,
        /// version to go back to
        #[arg(long, default_value_t = 0)]
        to: i64,
        #[command(flatten)]
        ns: Namespace,
    },
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        self.run_on::<v1::Config>(env).await
    }
}

impl Verb {
    pub async fn run_on<K: Versioned>(self, env: &mut Env<'_>) -> Result<()> {
        let hub = env.hub().await?;
        match self {
            Verb::Set { name, data, ns } => {
                let data = data.read()?;
                ensure!(!data.is_empty(), "give KEY=VALUE, --from-file or --from-env-file");
                let req = v1::GetRequest { namespace: ns.namespace, name, ..Default::default() };
                let read = async || match K::get(&hub, req.clone()).await {
                    Err(e) if e.code == ErrorCode::NotFound => {
                        let mut new = K::default();
                        let meta = new.meta_mut();
                        (meta.namespace, meta.name) = (req.namespace.clone(), req.name.clone());
                        Ok(new)
                    }
                    found => found,
                };
                let change = |object: &mut K| data.iter().try_for_each(|(k, v)| object.set(k.clone(), v.clone()));
                let write = async |mut object: K| {
                    if !object.meta_mut().id.is_empty() {
                        return K::update(&hub, object).await;
                    }
                    K::create(&hub, object).await.map_err(|e| match e.code {
                        // Somebody else was faster: start over with theirs.
                        ErrorCode::AlreadyExists => ConnectError::new(ErrorCode::Aborted, "created meanwhile"),
                        _ => e,
                    })
                };
                env.print(&[rewrite(read, change, write).await?])
            }
            Verb::Unset { name, keys, ns } => {
                let change = |object: &mut K| {
                    let missing = keys.iter().find(|key| !object.unset(key));
                    missing.map_or(Ok(()), |key| bail!("{name} has no key {key:?}"))
                };
                env.update(&ns.namespace, &name, change).await
            }
            Verb::History { name, ns } => {
                let req = v1::GetRequest { namespace: ns.namespace, name, ..Default::default() };
                env.print(&K::get(&hub, req).await?.versions())
            }
            Verb::Rollback { name, to, ns } => env.print(&[K::rollback(&hub, ns.namespace, name, to).await?]),
        }
    }
}

/// A Config or a Secret.
pub trait Versioned: Kind {
    fn set(&mut self, key: String, value: Vec<u8>) -> Result<()>;
    /// Whether there was such a key.
    fn unset(&mut self, key: &str) -> bool;
    fn versions(&self) -> Vec<Version>;
    async fn create(hub: &Client, object: Self) -> Result<Self, ConnectError>;
    async fn rollback(hub: &Client, namespace: String, name: String, version: i64) -> Result<Self, ConnectError>;
}

macro_rules! versioned {
    ($kind:ident, $client:ident {
        $create:ident($create_req:ident.$field:ident), $rollback:ident($rollback_req:ident)
    }, $value:expr) => {
        impl $crate::configs::Versioned for ::atellar_api::v1::$kind {
            fn set(&mut self, key: String, value: Vec<u8>) -> ::anyhow::Result<()> {
                let value = $value(&key, value)?;
                self.data.insert(key, value);
                Ok(())
            }

            fn unset(&mut self, key: &str) -> bool {
                self.data.remove(key).is_some()
            }

            fn versions(&self) -> Vec<$crate::configs::Version> {
                let versions = self.history.iter();
                versions.map(|r| $crate::configs::Version::new(r.version, &r.create_time, r.data.keys())).collect()
            }

            async fn create(hub: &::atellar_client::Client, object: Self) -> Result<Self, ::connectrpc::ConnectError> {
                let req = ::atellar_api::v1::$create_req { $field: object.into(), ..Default::default() };
                Ok(hub.$client.$create(req).await?.into_owned())
            }

            async fn rollback(
                hub: &::atellar_client::Client,
                namespace: String,
                name: String,
                version: i64,
            ) -> Result<Self, ::connectrpc::ConnectError> {
                let req = ::atellar_api::v1::$rollback_req { namespace, name, version, ..Default::default() };
                Ok(hub.$client.$rollback(req).await?.into_owned())
            }
        }
    };
}
pub(crate) use versioned;

versioned!(Config, configs {
    create_config(CreateConfigRequest.config), rollback_config(RollbackConfigRequest)
}, |key: &str, value| String::from_utf8(value).with_context(|| format!("{key}: not text; use a secret")));

/// One kept version of the data.
#[derive(Serialize)]
pub struct Version {
    version: i64,
    created: String,
    keys: Vec<String>,
}

impl Version {
    pub fn new<'a>(version: i64, created: &Timestamp, keys: impl Iterator<Item = &'a String>) -> Self {
        let mut keys: Vec<_> = keys.cloned().collect();
        keys.sort();
        Self { version, created: local(created, DATE_TIME), keys }
    }
}

impl Row for Version {
    const COLUMNS: &'static [&'static str] = &["VERSION", "CREATED", "KEYS"];

    fn row(&self) -> Vec<String> {
        vec![self.version.to_string(), self.created.clone(), self.keys.join(",")]
    }
}

/// Data from the command line and files.
#[derive(Args)]
pub struct Data {
    #[arg(value_name = "KEY=VALUE", value_parser = label)]
    values: Vec<(String, String)>,
    /// file with a KEY=VALUE per line, such as .env (repeatable)
    #[arg(long, value_name = "PATH")]
    from_env_file: Vec<String>,
    /// [KEY=]PATH, the key defaults to the file name (repeatable)
    #[arg(long)]
    from_file: Vec<String>,
}

impl Data {
    /// Later sources win: env files, files, then the command line.
    fn read(self) -> Result<Vec<(String, Vec<u8>)>> {
        let mut data = Vec::new();
        for path in self.from_env_file {
            let text = std::fs::read_to_string(&path).with_context(|| path.clone())?;
            data.extend(env_file(&text).with_context(|| path)?);
        }
        for file in self.from_file {
            let (key, path) = match file.split_once('=') {
                Some((key, path)) => (key.into(), path),
                None => (Path::new(&file).file_name().unwrap_or_default().to_string_lossy().into_owned(), &*file),
            };
            data.push((key, std::fs::read(path).with_context(|| path.to_owned())?));
        }
        data.extend(self.values.into_iter().map(|(key, value)| (key, value.into())));
        Ok(data)
    }
}

/// Reads the lines of an env file. Values may stand in quotes; nothing in them
/// is expanded, so a `$` in a password stays what it is.
fn env_file(text: &str) -> Result<Vec<(String, Vec<u8>)>> {
    let mut data = Vec::new();
    for (i, line) in text.lines().map(str::trim).enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // The line may hold a password, so an error names only its number.
        let (key, value) = line
            .strip_prefix("export ")
            .unwrap_or(line)
            .split_once('=')
            .with_context(|| format!("line {}: want KEY=VALUE", i + 1))?;
        let value = value.trim();
        let value = match value.chars().next().filter(|c| matches!(c, '"' | '\'')) {
            Some(quote) => value[1..]
                .strip_suffix(quote)
                .with_context(|| format!("line {}: the closing quote is missing", i + 1))?,
            None => value,
        };
        data.push((key.trim().into(), value.into()));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_files() {
        for (text, want) in [
            ("", Ok(vec![])),
            ("# a\n\n A = 1 \nexport B=x=y\r\n", Ok(vec![("A", "1"), ("B", "x=y")])),
            ("A=\"p$x #1\"\nB=' b '\nC=\nD=it's", Ok(vec![("A", "p$x #1"), ("B", " b "), ("C", ""), ("D", "it's")])),
            ("A=1\nsecret", Err("line 2: want KEY=VALUE")),
            ("A=\"x", Err("line 1: the closing quote is missing")),
            ("A=\"", Err("line 1: the closing quote is missing")),
        ] {
            let want = want.map(|w| w.into_iter().map(|(k, v)| (k.to_owned(), v.as_bytes().to_vec())).collect());
            assert_eq!(env_file(text).map_err(|e| e.to_string()), want.map_err(str::to_owned), "{text}");
        }
    }
}
