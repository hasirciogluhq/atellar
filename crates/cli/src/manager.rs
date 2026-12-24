use std::path::PathBuf;

use anyhow::{Result, bail, ensure};
use clap::{Args, Subcommand};

use crate::install::{Install, joined, local_postgres};
use crate::{Env, init_logging};

#[derive(Subcommand)]
pub enum Command {
    /// Register this Manager with the Hub and save its credentials
    #[command(long_about = "Register this Manager with the Hub using a manager join token
(atellar join-tokens create --kind manager --cluster <name>). The Hub is
trusted through the CA hash printed with the token. The credentials file
is the Manager's configuration; copy it to every replica of the cluster.
Then run \"manager install\" to start the Manager as a service.")]
    Join(Join),
    /// Install and start the atellar-manager service
    #[command(long_about = "Install the Manager as the service atellar-manager (systemd or OpenRC) and
start it. Run \"manager join\" first: the service runs with the credentials
it saved. The flags are those of \"manager run\"; the ones set on the command
line or in the environment are saved to /etc/atellar/manager.env (mode
0600, it may hold the database URL), which the service reads on start.
Run it again to change them. The service starts after PostgreSQL when the
database URL points at this host.")]
    Install(Install<Flags>),
    /// Run the Manager process (the service manager runs this)
    #[command(long_about = "Run the Manager. Without a database it keeps state in memory and must be
the only replica; it rebuilds the cluster from agent reports on restart.
With PostgreSQL several replicas share the store and elect a leader.
Every flag can also be set from the environment variable in its help.")]
    Run(Flags),
}

#[derive(Args)]
pub struct Join {
    /// Hub address (host:port)
    #[arg(long)]
    hub: String,
    /// manager join token
    #[arg(long)]
    token: String,
    /// Hub CA hash (sha256:...)
    #[arg(long)]
    ca_cert_hash: String,
    /// where to save the credentials
    #[arg(long, default_value = "/etc/atellar/manager.json")]
    credentials: PathBuf,
}

/// The flags of manager run and manager install.
#[derive(Args)]
pub struct Flags {
    /// listen address
    #[arg(long, env = "ATELLAR_LISTEN", default_value = ":7441")]
    #[expect(dead_code, reason = "read by the Manager, which `run` does not start yet")]
    listen: String,
    /// host:port nodes reach this replica on
    #[arg(long, env = "ATELLAR_ADVERTISE")]
    advertise: String,
    /// credentials file from "manager join"
    #[arg(long, env = "ATELLAR_CREDENTIALS", default_value = "/etc/atellar/manager.json")]
    credentials: PathBuf,
    /// PostgreSQL URL; empty keeps state in memory
    #[arg(long, env = "ATELLAR_DATABASE_URL")]
    database_url: String,
}

impl Flags {
    fn check(&self) -> Result<()> {
        ensure!(!self.advertise.is_empty(), "--advertise is required: the address nodes reach this Manager on");
        Ok(())
    }
}

impl Command {
    pub async fn run(self, env: &mut Env<'_>) -> Result<()> {
        match self {
            Command::Join(j) => {
                if j.hub.is_empty() || j.token.is_empty() || j.ca_cert_hash.is_empty() {
                    bail!("--hub, --token and --ca-cert-hash are required");
                }
                let cluster = role::join(&j, env.host.path(&j.credentials)).await?;
                writeln!(env.out, "joined cluster {cluster}; credentials in {}", j.credentials.display())?;
                Ok(writeln!(env.out, "next: atellar manager install --advertise <host:port nodes reach>")?)
            }
            Command::Install(install) => {
                install.flags.check()?;
                joined(env, &install.flags.credentials, "manager")?;
                let after = local_postgres(&install.flags.database_url)?;
                install.run(
                    env,
                    "manager",
                    "Atellar Manager",
                    after,
                    "next: atellar join-tokens create --cluster <cluster>, then atellar agent join and atellar agent install on every node",
                )
            }
            Command::Run(flags) => {
                flags.check()?;
                init_logging();
                role::run(flags).await
            }
        }
    }
}

/// The calls into the Manager crate, which is still empty.
mod role {
    use super::{Flags, Join, PathBuf, Result, bail};

    /// Joins, saves the credentials and returns the cluster.
    pub async fn join(_: &Join, _credentials: PathBuf) -> Result<String> {
        bail!("this build does not contain the Manager yet")
    }

    pub async fn run(_: Flags) -> Result<()> {
        bail!("this build does not contain the Manager yet")
    }
}
