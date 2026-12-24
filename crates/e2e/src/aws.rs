//! The AWS topology. OpenTofu (`tools/tofu/aws`) owns the AWS resources; this
//! file only sets the nodes up. Nothing here creates or deletes AWS resources.

use std::collections::HashMap;

use anyhow::Result;
use clap::Subcommand;
use futures::future::try_join_all;
use serde::Deserialize;
use tokio::process::Command;

use crate::Operation;
use crate::process::{Timeouts, check};
use crate::ssh::{DeployStep, Machines};
use crate::topology::{Node, Role, TOPOLOGY};

#[derive(Subcommand)]
pub enum AwsCommand {
    /// install the packages of every node and ready it for its role
    Setup,
    #[command(flatten)]
    Deploy(DeployStep),
    #[command(flatten)]
    Operation(Operation),
}

pub async fn main(command: AwsCommand, timeouts: Timeouts) -> Result<()> {
    match command {
        AwsCommand::Setup => setup(&machines(addresses().await?), timeouts).await,
        // Needs no topology.
        AwsCommand::Deploy(step @ DeployStep::Build(_)) => machines(HashMap::new()).deploy(step, timeouts).await,
        AwsCommand::Deploy(step) => machines(addresses().await?).deploy(step, timeouts).await,
        AwsCommand::Operation(operation) => operation.run(&machines(addresses().await?), timeouts).await,
    }
}

fn machines(addresses: HashMap<String, String>) -> Machines {
    Machines { name: "aws", dir: ".e2e/aws".into(), arch: "arm64", addresses, nat_range: |_| TOPOLOGY.vpc_cidr.clone() }
}

/// Asks OpenTofu for the public addresses.
async fn addresses() -> Result<HashMap<String, String>> {
    let output = ["-chdir=tools/tofu/aws", "output", "-json", "nodes"];
    parse_addresses(&check(Command::new("tofu").args(output)).await?.out)
}

fn parse_addresses(nodes: &str) -> Result<HashMap<String, String>> {
    #[derive(Deserialize)]
    struct Instance {
        public_ip: Option<String>,
    }
    let nodes: HashMap<String, Instance> = serde_json::from_str(nodes)?;
    Ok(nodes.into_iter().filter_map(|(name, i)| Some((name, i.public_ip?))).collect())
}

/// The system VM and the NATs go first: NATed workers are reached through the
/// one and reach the internet through the others.
async fn setup(machines: &Machines, timeouts: Timeouts) -> Result<()> {
    let one = async |node: &Node| {
        let connect = async || check(&mut machines.ssh(&node.name, "true")).await.map(Some);
        timeouts.until(&format!("ssh to {}", node.name), 300, connect).await?;
        let second_interface = node.role == Role::Worker && node.public && node.segment.is_some();
        let interfaces = if second_interface { "2" } else { "1" };
        let install = include_str!("../scripts/aws-install.sh");
        machines.script(&node.name, install, &[node.role.name(), &node.name, interfaces]).await?;
        machines.prepare(node).await?;
        println!("{}: set up", node.name);
        anyhow::Ok(())
    };
    try_join_all(TOPOLOGY.nodes.iter().filter(|n| n.role != Role::Worker).map(one)).await?;
    try_join_all(TOPOLOGY.workers().map(one)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_of_public_nodes() {
        let nodes = r#"{"c1-w1": {"public_ip": "16.1.2.3", "private_ip": "10.90.0.4", "relay": true},
                        "c1-w2": {"public_ip": null, "private_ip": "10.90.2.5"}}"#;
        assert_eq!(parse_addresses(nodes).unwrap(), HashMap::from([("c1-w1".to_owned(), "16.1.2.3".to_owned())]));
    }
}
