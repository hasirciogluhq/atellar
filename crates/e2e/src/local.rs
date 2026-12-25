//! The local topology: every node is a privileged Docker container on this
//! machine.
//!
//! Networks: one "public" bridge (every public node's address, Hub and
//! Managers, the stand-in for the internet) and one internal bridge per segment
//! (no route out, no route to other segments). A worker without a public
//! address lives only in its segment and leaves through that segment's NAT
//! container, like on AWS.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use futures::future::try_join_all;
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair};
use tokio::process::Command;

use crate::Operation;
use crate::deploy::{Access, ControlPlane, LABEL, NatMode, container, remove_containers, run_container};
use crate::images::{Binaries, Images};
use crate::process::{Output, Timeouts, check, run};
use crate::suite::{self, WEB_IMAGE};
use crate::topology::{Node, Role, TOPOLOGY};

const DIR: &str = ".e2e/local";
/// The images of `up` and of `upgrade`.
const TAG: &str = "e2e";
const NEXT_TAG: &str = "e2e-next";
/// The first three octets of the public network and of each segment.
const PUBLIC: &str = "10.91.0";
const SEGMENTS: [(&str, &str); 2] = [("seg-a", "10.91.1"), ("seg-b", "10.91.2")];
/// Host number of a NAT in its segment.
const NAT_HOST: usize = 2;
/// The host names that the checks use on the internet.
const WEBSITE: &str = "example.com";
const DOCKER_HUB: &str = "registry-1.docker.io";

#[derive(Subcommand)]
pub enum LocalCommand {
    /// build the images
    Build(Binaries),
    /// build the images and create the topology, in place of an existing one
    Up {
        /// use the images that `local build` made, or that were loaded into Docker
        #[arg(long)]
        no_build: bool,
        #[command(flatten)]
        binaries: Binaries,
    },
    /// replace the Hub, the Managers and the agents of the running topology by other binaries, in this
    /// order, and check that no container restarts and traffic goes on
    Upgrade(Binaries),
    /// remove the containers and networks of the topology
    Down,
    #[command(flatten)]
    Operation(Operation),
}

pub async fn main(command: LocalCommand, timeouts: Timeouts) -> Result<()> {
    match command {
        LocalCommand::Build(binaries) => build(TAG, &binaries).await,
        LocalCommand::Up { no_build, binaries } => {
            if !no_build {
                build(TAG, &binaries).await?;
            }
            bridges_do_not_filter().await?;
            down().await?;
            up(timeouts).await
        }
        LocalCommand::Upgrade(binaries) => {
            build(NEXT_TAG, &binaries).await?;
            suite::undisturbed(&Local, timeouts, async || upgrade(timeouts).await).await
        }
        LocalCommand::Down => down().await,
        LocalCommand::Operation(operation) => operation.run(&Local, timeouts).await,
    }
}

struct Local;

impl Access for Local {
    async fn exec(&self, node: &str, command: &str) -> Result<Output> {
        run(&mut self.docker(&["exec", &container(node), "sh", "-c", command])?, "").await
    }

    fn docker(&self, args: &[&str]) -> Result<Command> {
        let mut docker = Command::new("docker");
        docker.args(args);
        Ok(docker)
    }

    fn node_ip(&self, node: &str) -> Result<String> {
        public_ip(node)
    }

    async fn kill(&self, worker: &str) -> Result<()> {
        docker(&["kill", &container(worker)]).await.map(drop)
    }

    async fn boot(&self, worker: &str) -> Result<()> {
        docker(&["start", &container(worker)]).await?;
        connect(TOPOLOGY.node(worker)?).await
    }

    fn nat_range(&self, nat: &Node) -> String {
        format!("{}.0/24", nat.segment.as_deref().and_then(prefix_of).expect("checked by tests"))
    }
}

fn prefix_of(segment: &str) -> Option<&'static str> {
    SEGMENTS.iter().find(|s| s.0 == segment).map(|s| s.1)
}

/// The host number of everything on the public network. A worker has the same
/// one in its segment.
fn host(name: &str) -> Option<usize> {
    let position = |names: Vec<&str>| names.iter().position(|n| *n == name);
    let services = ["hub", "postgres", "pebble", "internet", "registry"];
    let managers = TOPOLOGY.clusters();
    let nodes = TOPOLOGY.nodes.iter().map(|n| n.name.as_str()).collect();
    None.or_else(|| Some(2 + position(services.into())?))
        .or_else(|| Some(10 + managers.iter().position(|c| name.strip_prefix("manager-") == Some(c))?))
        .or_else(|| Some(20 + position(nodes)?))
}

fn public_ip(name: &str) -> Result<String> {
    Ok(format!("{PUBLIC}.{}", host(name).with_context(|| format!("no address for {name}"))?))
}

fn attach(network: &str, ip: &str) -> Vec<String> {
    vec!["--network".into(), container(network), "--ip".into(), ip.into()]
}

fn control_plane(tag: &str) -> Result<ControlPlane> {
    let manager = |cluster| Ok((cluster, format!("{}:7441", public_ip(&format!("manager-{cluster}"))?)));
    Ok(ControlPlane {
        images: Images::new(tag),
        network: |name| attach("public", &public_ip(name).expect("every part has a host number")),
        postgres: public_ip("postgres")?,
        hub: format!("{}:7440", public_ip("hub")?),
        managers: TOPOLOGY.clusters().into_iter().map(manager).collect::<Result<_>>()?,
    })
}

async fn docker(args: &[&str]) -> Result<String> {
    Ok(check(&mut Local.docker(args)?).await?.out)
}

async fn build(tag: &str, binaries: &Binaries) -> Result<()> {
    let platform = format!("linux/{}", crate::docker_arch());
    Images::new(tag).build(Path::new(DIR), binaries, "node", &platform).await
}

/// Fails where Docker's firewall sees the packets within a bridge: it drops what
/// NATed workers send to their NAT, because the destination is not in their
/// segment.
async fn bridges_do_not_filter() -> Result<()> {
    let sysctl = "/proc/sys/net/bridge/bridge-nf-call-iptables";
    let mut read = Local.docker(&["run", "--rm", "--network", "host", WEB_IMAGE, "cat", sysctl])?;
    ensure!(run(&mut read, "").await?.out != "1", "run `sysctl -w net.bridge.bridge-nf-call-iptables=0` on this host");
    Ok(())
}

async fn down() -> Result<()> {
    remove_containers(&Local).await?;
    let networks = docker(&["network", "ls", "-q", "--filter", &format!("label={LABEL}")]).await?;
    for network in networks.lines() {
        docker(&["network", "rm", network]).await?;
    }
    Ok(())
}

async fn up(timeouts: Timeouts) -> Result<()> {
    let network = async |name: &str, prefix: &str, options: &[&str]| {
        let (subnet, name) = (format!("{prefix}.0/24"), container(name));
        let create = ["network", "create", "--label", LABEL, "--subnet", &subnet];
        docker(&[&create, options, &[&name]].concat()).await
    };
    network("public", PUBLIC, &[]).await?;
    for (segment, prefix) in SEGMENTS {
        network(segment, prefix, &["--internal"]).await?;
    }
    let control_plane = control_plane(TAG)?;
    internet(&control_plane.images, timeouts).await?;
    control_plane.start(&Local, timeouts).await?;

    for nat in TOPOLOGY.with_role(Role::Nat) {
        let options = ["--cap-add", "NET_ADMIN", "--sysctl", "net.ipv4.ip_forward=1", "--entrypoint", "sleep"];
        node(nat, NAT_HOST, &options, &[&control_plane.images.agent, "infinity"]).await?;
        Local.nat(&nat.name, NatMode::Cone).await?;
    }
    try_join_all(TOPOLOGY.workers().map(|n| worker(n, &control_plane.images))).await?;
    control_plane.join_workers(&Local, timeouts, "").await
}

/// Upgrades in the documented order, one node after the other.
async fn upgrade(timeouts: Timeouts) -> Result<()> {
    let control_plane = control_plane(NEXT_TAG)?;
    let images = &control_plane.images;
    publish(&[&images.system], timeouts).await?;
    control_plane.upgrade(&Local, timeouts).await?;

    let binary = "/usr/local/bin/atellar";
    let next = docker(&["create", "--label", LABEL, &images.agent]).await?;
    let file = std::path::absolute(DIR)?.join("atellar-next").display().to_string();
    docker(&["cp", &format!("{next}:{binary}"), &file]).await?;
    docker(&["rm", &next]).await?;
    for worker in TOPOLOGY.workers() {
        docker(&["cp", &file, &format!("{}:{binary}", container(&worker.name))]).await?;
        let version = Local.must(&worker.name, "atellar version").await?;
        // The entrypoint starts the next one. DNS and ingress are other processes of the same name.
        let stop = "for p in /proc/[0-9]*; do \
                      if [ \"$(tr '\\0' ' ' <$p/cmdline)\" = 'atellar agent run ' ]; then kill ${p#/proc/}; fi; \
                    done 2>/dev/null";
        Local.must(&worker.name, stop).await?;
        let runs = async || {
            let nodes = Local.objects(&["nodes", "get", &worker.name]).await?;
            let status = &nodes.first().context("no node")?["status"];
            let new = status["agentVersion"].as_str().is_some_and(|v| version.contains(v));
            ensure!(new && status["state"] == "NODE_STATE_READY", "{} is not {version}: {status}", worker.name);
            Ok(Some(()))
        };
        timeouts.until("the new agent", 60, runs).await?;
    }
    println!("agents upgraded");
    Ok(())
}

/// Runs the container of a node on the networks that the topology gives it;
/// `segment_host` is its host number in its segment.
async fn node(node: &Node, segment_host: usize, options: &[&str], command: &[&str]) -> Result<()> {
    let mut networks = Vec::new();
    if node.public {
        networks.push(("public", public_ip(&node.name)?));
    }
    if let Some(segment) = &node.segment {
        let prefix = prefix_of(segment).with_context(|| format!("no local network for {segment}"))?;
        networks.push((segment, format!("{prefix}.{segment_host}")));
    }
    let (first, rest) = networks.split_first().context("a node needs a network")?;
    let first = attach(first.0, &first.1);
    let first: Vec<&str> = first.iter().map(String::as_str).collect();
    run_container(&Local, &node.name, &[&first, options].concat(), command).await?;
    for (network, ip) in rest {
        docker(&["network", "connect", "--ip", ip, &container(network), &container(&node.name)]).await?;
    }
    Ok(())
}

async fn worker(worker: &Node, images: &Images) -> Result<()> {
    let ca = std::path::absolute(DIR)?.join("internet/ca.pem");
    // containerd's snapshots need a real filesystem: overlay on the container's overlay fails.
    let options = ["--privileged", "--cgroupns", "private", "--tmpfs", "/run", "-v", "/var/lib/containerd"];
    let trust = ["-v", &format!("{}:/ca.pem:ro", ca.display())];
    let host = host(&worker.name).context("a worker has a host number")?;
    node(worker, host, &[&options[..], &trust].concat(), &[&images.agent]).await?;
    connect(worker).await
}

/// Gives a started worker its way to the internet.
async fn connect(worker: &Node) -> Result<()> {
    // Public workers leave through the public network's gateway, NATed ones through their NAT.
    let gateway = match worker.segment.as_deref().and_then(prefix_of) {
        Some(segment) if !worker.public => format!("{segment}.{NAT_HOST}"),
        _ => format!("{PUBLIC}.1"),
    };
    let dns = public_ip("internet")?;
    let setup = format!(
        "ip route replace default via {gateway} && echo nameserver {dns} > /etc/resolv.conf \
         && cat /ca.pem >> /etc/ssl/certs/ca-certificates.crt"
    );
    Local.must(&worker.name, &setup).await.map(drop)
}

/// Runs the part of the internet that nodes and checks use: DNS, a website and
/// Docker Hub, with the images that the nodes pull. The workers trust its CA.
async fn internet(images: &Images, timeouts: Timeouts) -> Result<()> {
    let dir = std::path::absolute(DIR)?.join("internet");
    std::fs::create_dir_all(&dir)?;
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.distinguished_name.push(DnType::CommonName, "Atellar e2e internet");
    let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate()?)?;
    let key = KeyPair::generate()?;
    let certificate = CertificateParams::new([DOCKER_HUB.to_owned()])?.signed_by(&key, &ca)?;
    for (file, pem) in [("ca.pem", ca.pem()), ("cert.pem", certificate.pem()), ("key.pem", key.serialize_pem())] {
        std::fs::write(dir.join(file), pem)?;
    }

    let (ip, registry) = (public_ip("internet")?, public_ip("registry")?);
    let network = attach("public", &ip);
    let network: Vec<&str> = network.iter().map(String::as_str).collect();
    let serve = format!(
        "mkdir /www && echo hello > /www/index.html && busybox httpd -h /www \
         && exec dnsmasq --keep-in-foreground --user=root --no-resolv --log-facility=- \
            --address=/{WEBSITE}/{ip} --address=/{DOCKER_HUB}/{registry} --address=/pebble/{}",
        public_ip("pebble")?
    );
    let options = [&network[..], &["--entrypoint", "sh"]].concat();
    run_container(&Local, "internet", &options, &[&images.agent, "-c", &serve]).await?;

    let network = attach("public", &registry);
    let network: Vec<&str> = network.iter().map(String::as_str).collect();
    let files = format!("{}:/tls:ro", dir.display());
    let options = [
        "-v",
        &files,
        "-p",
        "127.0.0.1::443",
        "-e",
        "REGISTRY_HTTP_ADDR=:443",
        "-e",
        "REGISTRY_HTTP_TLS_CERTIFICATE=/tls/cert.pem",
        "-e",
        "REGISTRY_HTTP_TLS_KEY=/tls/key.pem",
    ];
    run_container(&Local, "registry", &[&network[..], &options].concat(), &["registry:3"]).await?;

    if !run(&mut Local.docker(&["image", "inspect", WEB_IMAGE])?, "").await?.ok() {
        docker(&["pull", "-q", WEB_IMAGE]).await?;
    }
    publish(&[&images.system, WEB_IMAGE], timeouts).await
}

/// Pushes images to the stand-in for Docker Hub.
async fn publish(images: &[&str], timeouts: Timeouts) -> Result<()> {
    // Docker accepts any certificate from a registry on a loopback address.
    let address = docker(&["port", &container("registry"), "443"]).await?;
    let platform = format!("linux/{}", crate::docker_arch());
    for image in images {
        let pushed = format!("{address}/library/{image}");
        docker(&["tag", image, &pushed]).await?;
        let push = ["push", "-q", "--platform", &platform, &pushed];
        timeouts.until("the registry", 60, async || docker(&push).await.map(Some)).await?;
        docker(&["rmi", &pushed]).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn networks_match_the_topology() {
        assert!(SEGMENTS.iter().map(|s| s.0).eq(TOPOLOGY.segments.keys()));
        let plane = control_plane(TAG).unwrap();
        let names = ["hub", "postgres", "pebble", "internet", "registry", "manager-c1", "manager-c2", "manager-c3"];
        let names: Vec<&str> = names.into_iter().chain(TOPOLOGY.nodes.iter().map(|n| n.name.as_str())).collect();
        let addresses: BTreeSet<String> = names.iter().map(|n| public_ip(n).unwrap()).collect();
        assert_eq!(addresses.len(), names.len());
        assert_eq!(plane.managers[1], ("c2", "10.91.0.11:7441".to_owned()));
        assert!(public_ip("manager-c9").is_err());
        for nat in TOPOLOGY.with_role(Role::Nat) {
            assert!(Local.nat_range(nat).ends_with(".0/24"));
        }
    }
}
