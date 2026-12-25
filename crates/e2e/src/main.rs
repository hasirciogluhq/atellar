//! `atellar-e2e` builds the end-to-end topology of `tools/topology.json` on
//! Docker, Lima VMs or AWS and runs the checks against it. Run it from the
//! repository root. The README describes the topologies and commands.

mod aws;
mod deploy;
mod images;
mod lima;
mod local;
mod process;
mod ssh;
mod suite;
mod topology;

use anyhow::Result;
use clap::{Parser, Subcommand};

use deploy::{Access, NatMode};
use process::Timeouts;

/// Build the end-to-end topology and test Atellar on it
#[derive(Parser)]
#[command(name = "atellar-e2e")]
struct Cli {
    /// stretch every timeout by this factor, for slow machines
    #[arg(long, global = true, env = "ATELLAR_E2E_TIMEOUT_FACTOR", default_value_t = 1.0, value_name = "FACTOR")]
    timeout_factor: f64,
    #[command(subcommand)]
    topology: Topology,
}

#[derive(Subcommand)]
enum Topology {
    /// the topology as Docker containers on this machine
    #[command(subcommand)]
    Local(local::LocalCommand),
    /// the topology as Lima VMs on this machine: up, build, ship, control-plane, join, test
    #[command(subcommand)]
    Lima(lima::LimaCommand),
    /// the topology on AWS, after `tofu apply`: setup, build, ship, control-plane, join, test
    #[command(subcommand)]
    Aws(aws::AwsCommand),
}

/// What works the same on every running topology.
#[derive(Subcommand)]
enum Operation {
    /// list the clusters and nodes
    Status,
    /// switch a NAT: with cone hole punching works, with symmetric pairs need a relay
    Nat { nat: String, mode: NatMode },
    /// run a shell command as root on a node
    Exec {
        node: String,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// print the agent's log of a worker
    Logs { worker: String },
    /// run the operator CLI against the Hub
    Cli {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// measure the traffic between containers, to compare versions on one machine
    Load,
    /// run the end-to-end checks; they can be rerun freely
    Test {
        /// run only the checks whose name contains this text
        #[arg(long, default_value = "", hide_default_value = true)]
        only: String,
    },
}

impl Operation {
    async fn run(self, access: &impl Access, timeouts: Timeouts) -> Result<()> {
        match self {
            Self::Status => access.status().await,
            Self::Nat { nat, mode } => access.nat(&nat, mode).await,
            Self::Exec { node, command } => {
                println!("{}", access.must(&node, &command.join(" ")).await?);
                Ok(())
            }
            Self::Logs { worker } => {
                // With systemd the service logs to the journal.
                let log = "cat /var/log/atellar/atellar-agent.log 2>/dev/null || journalctl -u atellar-agent";
                println!("{}", access.must(&worker, log).await?);
                Ok(())
            }
            Self::Cli { args } => {
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                println!("{}", access.cli(&args).await?);
                Ok(())
            }
            Self::Load => suite::load(access, timeouts).await,
            Self::Test { only } => suite::run(access, timeouts, &only).await,
        }
    }
}

/// This machine's architecture, as Docker names it.
fn docker_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        _ => "amd64",
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let timeouts = Timeouts { factor: cli.timeout_factor };
    match cli.topology {
        Topology::Local(command) => local::main(command, timeouts).await,
        Topology::Lima(command) => lima::main(command, timeouts).await,
        Topology::Aws(command) => aws::main(command, timeouts).await,
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn command_line() {
        Cli::command().debug_assert();
        let cli = |line: &str| Cli::try_parse_from(line.split(' '));
        for line in [
            "e2e local up --no-build",
            "e2e local up --binary a --agent b",
            "e2e local upgrade --binary a",
            "e2e local test --timeout-factor 8 --only relay",
            "e2e lima control-plane",
            "e2e aws exec c1-w2 wg show",
            "e2e local cli -o json nodes list",
            "e2e local nat nat-b symmetric",
        ] {
            assert!(cli(line).is_ok(), "{line}");
        }
        for line in ["e2e", "e2e aws up", "e2e local nat nat-b open", "e2e local exec c1-w1"] {
            assert!(cli(line).is_err(), "{line}");
        }
    }
}
