//! Deploys Atellar on a topology of machines that are reached over SSH: the AWS
//! instances of `aws.rs`, the Lima VMs of `lima.rs`. One step per command.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use futures::future::try_join_all;
use tokio::process::Command;

use crate::deploy::{Access, ControlPlane, NatMode, remove_containers};
use crate::images::{Binaries, Images};
use crate::process::{Output, Timeouts, check, quote, quote_all, run};
use crate::topology::{Node, Role, TOPOLOGY};

/// The system VM serves the build to the workers here while they install it.
const SHIP_PORT: u16 = 8099;

#[derive(Subcommand)]
pub enum DeployStep {
    /// build the images
    Build(Binaries),
    /// load the images on the system VM and install the agent on the workers
    Ship,
    /// (re)start PostgreSQL, Pebble, the Hub and the Managers with empty state
    ControlPlane,
    /// admit the workers into their clusters and wait until all are ready
    Join,
}

/// A topology of machines.
pub struct Machines {
    /// Tag of its images.
    pub name: &'static str,
    /// Its local files, with an `ssh_config` that has one host per node name.
    pub dir: PathBuf,
    /// Architecture of the machines, as Docker names it.
    pub arch: &'static str,
    /// Address of every public node.
    pub addresses: HashMap<String, String>,
    pub nat_range: fn(&Node) -> String,
}

impl Access for Machines {
    async fn exec(&self, node: &str, command: &str) -> Result<Output> {
        run(&mut self.ssh(node, &format!("sudo sh -c {}", quote(command))), "").await
    }

    fn docker(&self, args: &[&str]) -> Result<Command> {
        Ok(self.ssh(&TOPOLOGY.system().name, &format!("sudo docker {}", quote_all(args))))
    }

    fn node_ip(&self, node: &str) -> Result<String> {
        self.addresses.get(node).cloned().with_context(|| format!("no public address of {node}"))
    }

    /// The machine itself stays: its interfaces would not come back everywhere.
    async fn kill(&self, worker: &str) -> Result<()> {
        let kill = "if command -v rc-service >/dev/null; then rc-service atellar-agent stop; \
                    else systemctl stop atellar-agent; fi; \
                    for t in $(ctr -n atellar tasks ls -q); do ctr -n atellar tasks kill -s KILL $t; done";
        self.must(worker, kill).await.map(drop)
    }

    async fn boot(&self, worker: &str) -> Result<()> {
        let start = "if command -v rc-service >/dev/null; then rc-service atellar-agent start; \
                     else systemctl start atellar-agent; fi";
        self.must(worker, start).await.map(drop)
    }

    fn nat_range(&self, nat: &Node) -> String {
        (self.nat_range)(nat)
    }
}

impl Machines {
    pub fn ssh(&self, node: &str, command: &str) -> Command {
        ssh(&self.dir, node, command)
    }

    /// Runs a shell script as root. A bare Alpine has only doas; Lima's has
    /// both, but lets the login user use only sudo.
    pub async fn script(&self, node: &str, script: &str, args: &[&str]) -> Result<()> {
        let command = format!("$(command -v sudo || echo doas) sh -s -- {}", quote_all(args));
        let output = run(&mut self.ssh(node, &command), script).await?;
        ensure!(output.ok(), "{node}: exit {}\n{}{}", output.code, output.out, output.err);
        Ok(())
    }

    /// Readies a machine for its role, once its packages are installed.
    pub async fn prepare(&self, node: &Node) -> Result<()> {
        self.script(&node.name, include_str!("../scripts/node.sh"), &[node.role.name()]).await?;
        if node.role == Role::Nat {
            self.nat(&node.name, NatMode::Cone).await?;
        }
        Ok(())
    }

    pub async fn deploy(&self, step: DeployStep, timeouts: Timeouts) -> Result<()> {
        match step {
            DeployStep::Build(binaries) => {
                let platform = format!("linux/{}", self.arch);
                Images::new(self.name).build(&self.dir, &binaries, "release", &platform).await
            }
            DeployStep::Ship => self.ship().await,
            DeployStep::ControlPlane => {
                remove_containers(self).await?;
                self.control_plane()?.start(self, timeouts).await
            }
            DeployStep::Join => {
                let hosts =
                    format!("(grep -q ' pebble$' /etc/hosts || echo '{} pebble' >> /etc/hosts)", self.system_ip()?);
                self.control_plane()?
                    .join_workers(self, timeouts, &format!(" && {hosts} && atellar agent install"))
                    .await
            }
        }
    }

    fn system_ip(&self) -> Result<String> {
        self.node_ip(&TOPOLOGY.system().name)
    }

    /// All parts share the system VM's network.
    fn control_plane(&self) -> Result<ControlPlane> {
        let ip = self.system_ip()?;
        Ok(ControlPlane {
            images: Images::new(self.name),
            network: |_| ["--network", "host"].map(Into::into).into(),
            postgres: "127.0.0.1".into(),
            hub: "127.0.0.1:7440".into(),
            managers: TOPOLOGY.clusters().into_iter().zip(7441..).map(|(c, p)| (c, format!("{ip}:{p}"))).collect(),
        })
    }

    /// Uploads the images once, to the system VM. The workers fetch the binary
    /// and the system image from there, so the upload speed of this machine
    /// hardly matters, and no registry is needed.
    async fn ship(&self) -> Result<()> {
        let images = Images::new(self.name);
        let system = &TOPOLOGY.system().name;
        let load = self.ssh(system, "gunzip | sudo docker load -q");
        let load: Vec<&str> = load.as_std().get_args().filter_map(|a| a.to_str()).collect();
        let upload = format!(
            "set -o pipefail; docker save {} | gzip | ssh {}",
            quote_all(&[&images.hub, &images.manager, &images.agent, &images.system]),
            quote_all(&load)
        );
        check(Command::new("bash").args(["-c", &upload])).await?;
        self.must(
            system,
            &format!(
                "set -e; docker rm -f atl-ship 2>/dev/null || true; rm -rf /tmp/ship; mkdir /tmp/ship
                 docker save -o /tmp/ship/image.tar {}
                 id=$(docker create {}); docker cp $id:/usr/local/bin/atellar /tmp/ship/atellar; docker rm $id
                 docker run -d --name atl-ship --network host -v /tmp/ship:/www:ro busybox:1.37 \
                   httpd -f -p {SHIP_PORT} -h /www",
                images.system, images.agent
            ),
        )
        .await?;
        let from = format!("http://{}:{SHIP_PORT}", self.system_ip()?);
        let install = format!(
            "curl -fsS -o /tmp/atellar {from}/atellar && install -m 755 /tmp/atellar /usr/local/bin/atellar \
             && rm /tmp/atellar && curl -fsS {from}/image.tar | ctr -n atellar images import -"
        );
        try_join_all(TOPOLOGY.workers().map(|n| self.must(&n.name, &install))).await?;
        self.must(system, "docker rm -f atl-ship && rm -rf /tmp/ship").await?;
        println!("shipped");
        Ok(())
    }
}

pub fn ssh(dir: &Path, node: &str, command: &str) -> Command {
    let mut ssh = Command::new("ssh");
    ssh.arg("-F").arg(dir.join("ssh_config")).args([node, command]);
    ssh
}
