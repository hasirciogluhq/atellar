use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};

use crate::install::{Install, joined};
use crate::spec::{self, Labels, List};
use crate::{Env, init_logging};

#[derive(Subcommand)]
pub enum Command {
    /// Register this node with its cluster's Manager and save its credentials
    #[command(long_about = "Register this node using a node join token
(atellar join-tokens create --cluster <name>). The Manager is trusted
through the CA hash printed with the token. Repeat --manager for every
Manager replica; the agent follows the leader among them. Then run
\"agent install\" to start the agent as a service.")]
    Join(Join),
    /// Install and start the atellar-agent service
    #[command(long_about = "Install the agent as the service atellar-agent (systemd or OpenRC), started
after containerd, and start it. Run \"agent join\" first: the service runs
with the credentials it saved. The flags are those of \"agent run\"; the
ones set on the command line or in the environment are saved to
/etc/atellar/agent.env (mode 0600), which the service reads on start.
Run it again to change them.")]
    Install(Install<Flags>),
    /// Run the node agent (the service manager runs this)
    #[command(long_about = "Run the agent. It needs root, containerd, cgroup v2 and a mounted bpffs.
Containers keep running when it stops or restarts. Every flag can also be
set from the environment variable in its help.")]
    Run(Flags),
}

#[derive(Args)]
pub struct Join {
    /// Manager address (host:port), repeatable
    #[arg(long, value_parser = spec::list)]
    manager: Vec<List>,
    /// node join token
    #[arg(long)]
    token: String,
    /// CA hash (sha256:...)
    #[arg(long)]
    ca_cert_hash: String,
    /// node name (default: the hostname)
    #[arg(long)]
    name: String,
    /// node label KEY=VALUE, repeatable (atellar.io/relay=true, atellar.io/ingress=true)
    #[arg(long, value_parser = spec::labels)]
    label: Vec<Labels>,
    /// where to save the credentials
    #[arg(long, default_value = "/etc/atellar/agent.json")]
    credentials: PathBuf,
}

/// The flags of agent run and agent install.
#[derive(Args)]
#[expect(dead_code, reason = "read by the agent, which `run` does not start yet")]
pub struct Flags {
    /// credentials file from "agent join"
    #[arg(long, env = "ATELLAR_CREDENTIALS", default_value = "/etc/atellar/agent.json")]
    credentials: PathBuf,
    /// containerd socket
    #[arg(long, env = "ATELLAR_CONTAINERD", default_value = "/run/containerd/containerd.sock")]
    containerd: PathBuf,
    /// cluster DNS domain, the containers' search path
    #[arg(long, env = "ATELLAR_DNS_DOMAIN", default_value = "atellar.internal")]
    dns_domain: String,
}

impl Command {
    pub async fn run(self, env: &mut Env<'_>) -> Result<()> {
        match self {
            Command::Join(mut j) => {
                if j.manager.concat().is_empty() || j.token.is_empty() || j.ca_cert_hash.is_empty() {
                    bail!("--manager, --token and --ca-cert-hash are required");
                }
                if j.name.is_empty() {
                    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname").context("hostname")?;
                    j.name = hostname.trim_end().into();
                }
                let cluster = role::join(&j, env.host.path(&j.credentials)).await?;
                let credentials = j.credentials.display();
                writeln!(env.out, "node {} joined cluster {cluster}; credentials in {credentials}", j.name)?;
                Ok(writeln!(env.out, "next: atellar agent install")?)
            }
            Command::Install(install) => {
                joined(env, &install.flags.credentials, "agent")?;
                install.run(
                    env,
                    "agent",
                    "Atellar node agent",
                    &["containerd"],
                    "next: atellar nodes list (on the operator machine) shows this node once it is ready",
                )
            }
            Command::Run(flags) => {
                init_logging();
                role::run(flags).await
            }
        }
    }
}

/// The calls into the agent crate, which is still empty.
mod role {
    use super::{Flags, Join, PathBuf, Result, bail};

    /// Joins, saves the credentials and returns the cluster.
    pub async fn join(_: &Join, _credentials: PathBuf) -> Result<String> {
        bail!("this build does not contain the agent yet")
    }

    pub async fn run(_: Flags) -> Result<()> {
        bail!("this build does not contain the agent yet")
    }
}
