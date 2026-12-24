use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use atellar_api::v1;
use atellar_client::Client;
use clap::{Args, Subcommand};
use connectrpc::ErrorCode;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::Env;
use crate::print::Table;

/// One Hub the CLI talks to, with the API key it uses.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Context {
    hub: String,
    pub token: String,
    ca_pem: String,
    /// When `token` was saved; an API key is replaced after a third of its
    /// lifetime, so a context in use never expires.
    pub renewed: Timestamp,
}

/// The operator's CLI configuration file.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    current: String,
    pub contexts: BTreeMap<String, Context>,
}

/// `$ATELLAR_CONFIG`, or `atellar/config.json` in the user's configuration
/// directory.
fn config_path() -> Result<PathBuf> {
    let var = |name| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(path) = var("ATELLAR_CONFIG") {
        return Ok(path);
    }
    let dir = if cfg!(target_os = "macos") {
        var("HOME").context("$HOME is not defined")?.join("Library/Application Support")
    } else if let Some(dir) = var("XDG_CONFIG_HOME") {
        ensure!(dir.is_absolute(), "path in $XDG_CONFIG_HOME is relative");
        dir
    } else {
        var("HOME").context("neither $XDG_CONFIG_HOME nor $HOME are defined")?.join(".config")
    };
    Ok(dir.join("atellar/config.json"))
}

impl Config {
    pub fn load() -> Result<(Config, PathBuf)> {
        let path = config_path()?;
        let config = match fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).with_context(|| path.display().to_string())?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e).with_context(|| path.display().to_string()),
        };
        Ok((config, path))
    }

    /// Writes the file readable by its owner only: it holds API keys.
    fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            DirBuilder::new().recursive(true).mode(0o700).create(dir).with_context(|| dir.display().to_string())?;
        }
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .and_then(|mut f| f.write_all(&serde_json::to_vec_pretty(self)?))
            .with_context(|| path.display().to_string())
    }

    pub fn edit(change: impl FnOnce(&mut Config) -> Result<()>) -> Result<()> {
        let (mut config, path) = Config::load()?;
        change(&mut config)?;
        config.save(&path)
    }
}

impl Env<'_> {
    /// The client of the selected context (`--context`, else the current one).
    pub async fn hub(&mut self) -> Result<Client> {
        if let Some(hub) = &self.hub {
            return Ok(hub.clone());
        }
        let (mut config, path) = Config::load()?;
        let name = if self.context.is_empty() { &config.current } else { &self.context };
        let Some(context) = config.contexts.get_mut(name) else {
            bail!("no Hub selected; run `atellar login` first");
        };
        let hub = Client::new(&context.hub, &context.token, &context.ca_pem)?;
        if Timestamp::now().duration_since(context.renewed) > SignedDuration::try_from(atellar_auth::KEY_TTL / 3)?
            && renew(&hub, context).await
            && let Err(e) = config.save(&path)
        {
            eprintln!("warning: saving the renewed API key: {e:#}");
        }
        Ok(self.hub.insert(hub).clone())
    }
}

/// Replaces the API key of the context and its client and reports whether the
/// context changed. The Hub admin token cannot be renewed and is kept; an
/// unreachable Hub leaves the key for the next command to renew.
async fn renew(hub: &Client, context: &mut Context) -> bool {
    let request = hub.api_keys.renew_api_key(v1::RenewApiKeyRequest::default());
    match tokio::time::timeout(Duration::from_secs(10), request).await {
        Ok(Ok(res)) => {
            context.token = res.into_owned().secret;
            hub.credential.set(&*context.token);
        }
        Ok(Err(e)) if e.code == ErrorCode::FailedPrecondition => {}
        _ => return false,
    }
    context.renewed = Timestamp::now();
    true
}

/// Save a Hub and an API key as a context and select it
#[derive(Args)]
#[command(long_about = "Save a Hub and an API key as a context and select it. The Hub is
trusted through its CA hash (printed by the Hub at start and with every
join token).")]
pub struct Login {
    /// Hub address (host:port)
    #[arg(long)]
    hub: String,
    /// API key or the Hub admin token
    #[arg(long)]
    token: String,
    /// Hub CA hash (sha256:...)
    #[arg(long)]
    ca_cert_hash: String,
    /// context name (default: the Hub address)
    #[arg(long)]
    name: String,
}

impl Login {
    pub async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let Login { hub, token, ca_cert_hash, mut name } = self;
        if hub.is_empty() || token.is_empty() || ca_cert_hash.is_empty() {
            bail!("--hub, --token and --ca-cert-hash are required");
        }
        let ca_pem = atellar_pki::fetch_ca(&hub, ca_cert_hash.parse()?).await?;
        let client = Client::new(&hub, &token, &ca_pem)?;
        let who = client.api_keys.who_am_i(v1::WhoAmIRequest::default()).await?.into_owned();
        if name.is_empty() {
            name.clone_from(&hub);
        }
        let done = format!("logged in to {hub} as {}; context {name:?} selected", who.subject);
        Config::edit(|config| {
            config.current.clone_from(&name);
            config.contexts.insert(name, Context { hub, token, ca_pem, renewed: Timestamp::now() });
            Ok(())
        })?;
        Ok(writeln!(env.out, "{done}")?)
    }
}

#[derive(Subcommand)]
pub enum Command {
    /// List contexts
    List,
    /// Select a context
    Use { name: String },
    /// Delete a context
    Delete { name: String },
}

impl Command {
    pub fn run(self, env: &mut Env<'_>) -> Result<()> {
        match self {
            Command::List => {
                let (config, _) = Config::load()?;
                let mut table = Table::new(&["CURRENT", "NAME", "HUB"]);
                for (name, context) in config.contexts {
                    let current = if name == config.current { "*" } else { "" };
                    table.row(vec![current.into(), name, context.hub]);
                }
                Ok(table.flush(env.out)?)
            }
            Command::Use { name } => Config::edit(|config| {
                ensure!(config.contexts.contains_key(&name), "no context {name:?}");
                config.current = name;
                Ok(())
            }),
            Command::Delete { name } => Config::edit(|config| {
                config.contexts.remove(&name);
                if config.current == name {
                    config.current.clear();
                }
                Ok(())
            }),
        }
    }
}
