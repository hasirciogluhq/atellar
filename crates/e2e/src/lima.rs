//! The Lima topology: one Alpine VM per node on this machine, each with its own
//! kernel, all cloned from one template VM that holds every package.
//!
//! Networks are Lima user-v2 networks (no root): "public" and one per segment.
//! Each has its own gateway to the internet, but a node only routes through the
//! public one: a worker without a public address has a single interface in its
//! segment and its default route points at that segment's NAT VM.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use futures::future::{join_all, try_join_all};
use tokio::process::Command;

use crate::Operation;
use crate::deploy::Access;
use crate::process::{Timeouts, check, run};
use crate::ssh::{DeployStep, Machines};
use crate::topology::{Node, Role, TOPOLOGY};

const DIR: &str = ".e2e/lima";
const TEMPLATE: &str = "atellar-template";
/// The first three octets of the Lima networks; each is named atl-<key>.
const NETWORKS: [(&str, &str); 3] = [("public", "192.168.110"), ("seg-a", "192.168.111"), ("seg-b", "192.168.112")];

/// Address of every node by network.
type Addresses = BTreeMap<String, BTreeMap<String, String>>;

#[derive(Subcommand)]
pub enum LimaCommand {
    /// create and start the VMs and ready them for their roles
    ///
    /// Run it again after the VMs restarted, then redeploy from control-plane:
    /// their addresses may have changed.
    Up,
    #[command(flatten)]
    Deploy(DeployStep),
    /// delete the VMs; the template and the networks stay
    Down,
    #[command(flatten)]
    Operation(Operation),
}

pub async fn main(command: LimaCommand, timeouts: Timeouts) -> Result<()> {
    match command {
        LimaCommand::Up => up().await,
        LimaCommand::Down => down().await,
        LimaCommand::Deploy(step) => machines()?.deploy(step, timeouts).await,
        LimaCommand::Operation(operation) => operation.run(&machines()?, timeouts).await,
    }
}

/// The VMs at the addresses that the last `up` found; before that, without any.
fn machines() -> Result<Machines> {
    let file = Path::new(DIR).join("nodes.json");
    let addresses: Addresses = match std::fs::read(&file) {
        Ok(json) => serde_json::from_slice(&json)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Addresses::new(),
        Err(e) => return Err(e).context(DIR),
    };
    Ok(machines_at(&addresses))
}

fn machines_at(addresses: &Addresses) -> Machines {
    let public = |(name, on): (&String, &BTreeMap<_, _>)| Some((name.clone(), String::clone(on.get("public")?)));
    Machines {
        name: "lima",
        dir: DIR.into(),
        arch: crate::docker_arch(),
        addresses: addresses.iter().filter_map(public).collect::<HashMap<_, _>>(),
        nat_range: |nat| format!("{}.0/24", prefix_of(nat.segment.as_deref().unwrap_or("public"))),
    }
}

fn prefix_of(network: &str) -> &'static str {
    NETWORKS.iter().find(|n| n.0 == network).expect("checked by tests").1
}

fn vm(node: &Node) -> String {
    format!("atl-e2e-{}", node.name)
}

fn networks_of(node: &Node) -> impl Iterator<Item = &str> {
    node.public.then_some("public").into_iter().chain(node.segment.as_deref())
}

async fn limactl(args: &[&str]) -> Result<String> {
    Ok(check(Command::new("limactl").arg("--tty=false").args(args)).await?.out)
}

/// Every VM of this machine with its status.
async fn vms() -> Result<HashMap<String, String>> {
    let list = limactl(&["list", "--format", "{{.Name}} {{.Status}}"]).await?;
    Ok(list.lines().filter_map(|l| l.split_once(' ')).map(|(n, s)| (n.into(), s.into())).collect())
}

fn lima_home() -> Result<PathBuf> {
    match std::env::var_os("LIMA_HOME") {
        Some(home) => Ok(home.into()),
        None => Ok(std::env::home_dir().context("no home directory")?.join(".lima")),
    }
}

/// Adds the networks to Lima's network file, where "networks" is the last key.
fn add_networks(lima: &Path) -> Result<()> {
    let path = lima.join("_config/networks.yaml");
    let have = std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
    let mut file = std::fs::OpenOptions::new().append(true).open(&path)?;
    for (name, prefix) in NETWORKS {
        if !have.contains(&format!("\n  atl-{name}:")) {
            writeln!(file, "  atl-{name}:\n    mode: user-v2\n    gateway: {prefix}.1\n    netmask: 255.255.255.0")?;
        }
    }
    Ok(())
}

/// Builds the VM every node is cloned from. Its size is set at creation: Lima
/// cannot shrink a disk later.
async fn create_template() -> Result<()> {
    let small = ["--cpus", "1", "--memory", "0.5", "--disk", "4", "--mount-none"];
    let plain = ["--set", ".containerd.system=false | .containerd.user=false", "template:alpine"];
    limactl(&[&["create", "--name", TEMPLATE], &small[..], &plain].concat()).await?;
    limactl(&["start", TEMPLATE]).await?;
    let install = ["shell", TEMPLATE, "sudo", "sh", "-s", "--", crate::docker_arch()];
    let output = run(Command::new("limactl").args(install), include_str!("../scripts/lima-template.sh")).await?;
    ensure!(output.ok(), "{TEMPLATE}: {}{}", output.out, output.err);
    limactl(&["stop", TEMPLATE]).await?;
    println!("built {TEMPLATE}");
    Ok(())
}

async fn up() -> Result<()> {
    let lima = lima_home()?;
    std::fs::create_dir_all(DIR)?;
    add_networks(&lima)?;
    let have = vms().await?;
    if !have.contains_key(TEMPLATE) {
        create_template().await?;
    }
    for node in TOPOLOGY.nodes.iter().filter(|n| !have.contains_key(&vm(n))) {
        let networks: Vec<String> = networks_of(node).map(|n| format!("--network=lima:atl-{n}")).collect();
        let mut args = vec!["clone"];
        args.extend(networks.iter().map(String::as_str));
        // The control plane needs more than the template has.
        if node.role == Role::System {
            args.extend(["--memory", "1"]);
        }
        let vm = vm(node);
        // Nothing of a VM is forwarded to this machine: the CLI runs next to the Hub.
        let forwards = r#".portForwards = [{"guestPortRange": [1, 65535], "ignore": true}]"#;
        args.extend(["--set", forwards, TEMPLATE, &vm]);
        limactl(&args).await?;
    }
    // The first VM on a network starts that network's daemon, and a VM that starts meanwhile
    // fails to connect. The NATs are on every network between them, so they start first, one by
    // one.
    let stopped = TOPOLOGY.nodes.iter().filter(|n| have.get(&vm(n)).is_none_or(|s| s != "Running"));
    let (nats, others): (Vec<&Node>, Vec<&Node>) = stopped.partition(|n| n.role == Role::Nat);
    for nat in nats {
        limactl(&["start", &vm(nat)]).await?;
    }
    try_join_all(others.into_iter().map(async |n| limactl(&["start", &vm(n)]).await)).await?;
    // Lima writes one SSH config per VM: the port changes with every start.
    let mut config = String::new();
    for node in &TOPOLOGY.nodes {
        let own = std::fs::read_to_string(lima.join(vm(node)).join("ssh.config"))?;
        config += &rename_ssh_host(&own, &node.name);
    }
    std::fs::write(Path::new(DIR).join("ssh_config"), config)?;

    let machines = machines_at(&Addresses::new());
    let addresses = try_join_all(TOPOLOGY.nodes.iter().map(async |node| {
        let shown = machines.must(&node.name, "ip -4 -o addr show").await?;
        let on = networks_of(node).map(|network| {
            let ip = address_in(&shown, prefix_of(network));
            Ok((network.to_owned(), ip.with_context(|| format!("{}: no address on {network}", node.name))?))
        });
        anyhow::Ok((node.name.clone(), on.collect::<Result<_>>()?))
    }));
    let addresses: Addresses = addresses.await?.into_iter().collect();
    std::fs::write(Path::new(DIR).join("nodes.json"), serde_json::to_string_pretty(&addresses)?)?;

    let machines = machines_at(&addresses);
    let ready = join_all(TOPOLOGY.nodes.iter().map(async |node| {
        if !node.public {
            let nat = TOPOLOGY.nat_for(node).context("no NAT")?;
            let segment = nat.segment.as_deref().unwrap_or_default();
            let route = format!("ip route replace default via {}", addresses[&nat.name][segment]);
            machines.must(&node.name, &route).await?;
        }
        machines.prepare(node).await?;
        println!("{}: up {:?}", node.name, addresses[&node.name]);
        Ok(())
    }));
    ready.await.into_iter().collect()
}

async fn down() -> Result<()> {
    let ours: Vec<String> = vms().await?.into_keys().filter(|v| v.starts_with("atl-e2e-")).collect();
    if !ours.is_empty() {
        let ours: Vec<&str> = ours.iter().map(String::as_str).collect();
        limactl(&[&["delete", "--force"], &ours[..]].concat()).await?;
    }
    println!("deleted {} VMs", ours.len());
    Ok(())
}

/// Gives the only host of an SSH config another name.
fn rename_ssh_host(config: &str, name: &str) -> String {
    let line = |l: &str| if l.starts_with("Host ") { format!("Host {name}\n") } else { format!("{l}\n") };
    config.lines().map(line).collect()
}

/// The address that starts with `prefix` in the output of `ip -o addr show`.
fn address_in(shown: &str, prefix: &str) -> Option<String> {
    let mut words = shown.split_whitespace().filter_map(|w| w.split_once('/'));
    words.find(|(ip, _)| ip.strip_prefix(prefix).is_some_and(|host| host.starts_with('.'))).map(|(ip, _)| ip.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn networks_match_the_topology() {
        assert!(NETWORKS[1..].iter().map(|n| n.0).eq(TOPOLOGY.segments.keys()));
        assert_eq!((machines_at(&Addresses::new()).nat_range)(TOPOLOGY.node("nat-b").unwrap()), "192.168.112.0/24");
    }

    #[test]
    fn reads_addresses() {
        let shown = "1: lo    inet 127.0.0.1/8 scope host lo\n\
                     2: eth0    inet 192.168.110.4/24 brd 192.168.110.255 scope global eth0\n\
                     3: eth1    inet 192.168.11.9/24 scope global eth1";
        assert_eq!(address_in(shown, "192.168.110").as_deref(), Some("192.168.110.4"));
        assert_eq!(address_in(shown, "192.168.11").as_deref(), Some("192.168.11.9"));
        assert_eq!(address_in(shown, "192.168.112"), None);
    }

    #[test]
    fn renames_the_ssh_host() {
        let config = "# Lima\nHost lima-atl-e2e-c1-w1\n  HostName 127.0.0.1\n  Port 60022\n";
        assert_eq!(rename_ssh_host(config, "c1-w1"), "# Lima\nHost c1-w1\n  HostName 127.0.0.1\n  Port 60022\n");
    }

    #[test]
    fn adds_networks_once() {
        let home = std::env::temp_dir().join(format!("atellar-e2e-{}", std::process::id()));
        std::fs::create_dir_all(home.join("_config")).unwrap();
        let file = home.join("_config/networks.yaml");
        std::fs::write(&file, "networks:\n  shared:\n    mode: shared\n").unwrap();
        add_networks(&home).unwrap();
        let once = std::fs::read_to_string(&file).unwrap();
        add_networks(&home).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), once);
        assert!(once.contains("\n  atl-seg-b:\n    mode: user-v2\n    gateway: 192.168.112.1\n"), "{once}");
        std::fs::remove_dir_all(home).unwrap();
    }
}
