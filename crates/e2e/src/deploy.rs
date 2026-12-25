//! What every topology has in common: access to its nodes and its control
//! plane, and the steps that turn prepared nodes into a running installation.

use anyhow::{Context, Result, ensure};
use base64::prelude::{BASE64_STANDARD, Engine};
use clap::ValueEnum;
use futures::future::try_join_all;
use serde_json::Value;
use tokio::process::Command;

use crate::images::Images;
use crate::process::{self, Output, Timeouts, check};
use crate::topology::{Node, TOPOLOGY};

/// Marks everything that belongs to a topology and may be removed with it.
pub const LABEL: &str = "atellar-e2e";
pub const PEBBLE_IMAGE: &str = "ghcr.io/letsencrypt/pebble:2.10.3";
/// Pebble's own certificate and its CA, a volume that the Hub shares.
const PEBBLE_CERTS: &str = "/test/certs";

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum NatMode {
    /// Keeps source ports: hole punching works.
    Cone,
    /// Picks a new port per destination: pairs behind the NAT need a relay.
    Symmetric,
}

/// The access that the checks and the deployment need to a topology.
pub trait Access {
    /// Runs a shell command as root on a node.
    async fn exec(&self, node: &str, command: &str) -> Result<Output>;

    /// `docker <args>` on the machine that runs the control plane.
    fn docker(&self, args: &[&str]) -> Result<Command>;

    /// A node's public address.
    fn node_ip(&self, node: &str) -> Result<String>;

    /// Ends everything that runs on a worker at once, like a power failure.
    async fn kill(&self, worker: &str) -> Result<()>;

    /// Starts a killed worker.
    async fn boot(&self, worker: &str) -> Result<()>;

    /// The addresses that a NAT translates when they leave this range.
    fn nat_range(&self, nat: &Node) -> String;

    async fn must(&self, node: &str, command: &str) -> Result<String> {
        let output = self.exec(node, command).await?;
        ensure!(output.ok(), "{node}: {command}: exit {}\n{}{}", output.code, output.out, output.err);
        Ok(output.out)
    }

    /// Runs the operator CLI next to the Hub, where `control_plane` logged it in.
    async fn cli(&self, args: &[&str]) -> Result<String> {
        let hub = container("hub");
        let command = [&["exec", &hub, "atellar"], args].concat();
        let output = process::run(&mut self.docker(&command)?, "").await?;
        ensure!(output.ok(), "atellar {}: {}{}", args.join(" "), output.err, output.out);
        Ok(output.out)
    }

    /// The objects that a CLI command prints.
    async fn objects(&self, args: &[&str]) -> Result<Vec<Value>> {
        let out = self.cli(&[&["-o", "json"], args].concat()).await?;
        serde_json::Deserializer::from_str(&out).into_iter().collect::<Result<_, _>>().with_context(|| out.clone())
    }

    /// Switches a NAT. Like a home router, it drops unsolicited UDP to itself
    /// before conntrack confirms it: a confirmed entry would steal the port of
    /// the mapping that a hole punch is about to create. The NAT's own packets
    /// are not translated: a random port would break the SSH session to it.
    /// Flushing conntrack applies the mode to existing flows.
    async fn nat(&self, name: &str, mode: NatMode) -> Result<()> {
        let inside = self.nat_range(TOPOLOGY.node(name)?);
        let random = match mode {
            NatMode::Cone => "",
            NatMode::Symmetric => " --random-fully",
        };
        self.must(
            name,
            &format!(
                "iptables -F INPUT && iptables -t nat -F POSTROUTING \
                 && iptables -A INPUT ! -s {inside} -p udp -m conntrack --ctstate NEW -j DROP \
                 && iptables -t nat -A POSTROUTING -s {inside} ! -d {inside} \
                    -m addrtype ! --src-type LOCAL -j MASQUERADE{random} \
                 && conntrack -F"
            ),
        )
        .await?;
        println!("{name}: {mode:?}");
        Ok(())
    }

    async fn status(&self) -> Result<()> {
        println!("{}\n\n{}", self.cli(&["clusters", "list"]).await?, self.cli(&["nodes", "list"]).await?);
        Ok(())
    }
}

/// The container name of a node or a part of the control plane.
pub fn container(name: &str) -> String {
    format!("atl-e2e-{name}")
}

/// Where the control plane runs. Its parts find each other at `postgres`,
/// `hub` and the Managers' own addresses.
pub struct ControlPlane {
    pub images: Images,
    /// `docker run` arguments that attach a part to the network.
    pub network: fn(&str) -> Vec<String>,
    /// IP address of PostgreSQL.
    pub postgres: String,
    /// host:port of the Hub.
    pub hub: String,
    /// host:port that the Managers advertise, by cluster.
    pub managers: Vec<(&'static str, String)>,
}

/// Runs a container of the topology in the background.
pub async fn run_container(access: &impl Access, name: &str, options: &[&str], command: &[&str]) -> Result<()> {
    let container = container(name);
    let args = [&["run", "-d", "--name", &container, "--hostname", name, "--label", LABEL], options, command].concat();
    check(&mut access.docker(&args)?).await.map(drop)
}

/// Removes every container of the topology, with its volumes.
pub async fn remove_containers(access: &impl Access) -> Result<()> {
    let filter = format!("label={LABEL}");
    let listed = check(&mut access.docker(&["ps", "-aq", "--filter", &filter])?).await?;
    let ids: Vec<&str> = listed.out.lines().collect();
    if !ids.is_empty() {
        check(&mut access.docker(&[&["rm", "-f", "-v"], &ids[..]].concat())?).await?;
    }
    println!("removed {} containers", ids.len());
    Ok(())
}

impl ControlPlane {
    /// Runs PostgreSQL, Pebble, the Hub and the Managers with empty state.
    /// PostgreSQL stores the Hub and the first cluster, the others use the
    /// memory store. Pebble is the ACME server of the ingress certificates; it
    /// skips validation, so test host names need no DNS. Ingress nodes reach it
    /// as "pebble", a name in its certificate.
    pub async fn start(&self, access: &impl Access, timeouts: Timeouts) -> Result<()> {
        let run = async |name: &str, options: &[&str], command: &[&str]| {
            let network = (self.network)(name);
            let network: Vec<&str> = network.iter().map(String::as_str).collect();
            run_container(access, name, &[&network, options].concat(), command).await
        };
        let database =
            |name: &str| format!("postgres://postgres:atellar@{}:5432/{name}?sslmode=disable", self.postgres);

        run("postgres", &["-e", "POSTGRES_PASSWORD=atellar", "-e", "POSTGRES_DB=hub"], &["postgres:17-alpine"]).await?;
        // Over TCP: PostgreSQL's own setup only listens on the Unix socket.
        let create = ["exec", &container("postgres"), "psql", "-qU", "postgres", "-h", "127.0.0.1"];
        let create = [&create[..], &["-c", "create database c1"]].concat();
        timeouts
            .until("postgres", 180, async || {
                check(&mut access.docker(&create)?).await?;
                Ok(Some(()))
            })
            .await?;

        let certs = ["-v", PEBBLE_CERTS, "-e", "PEBBLE_VA_ALWAYS_VALID=1", "-e", "PEBBLE_VA_NOSLEEP=1"];
        run("pebble", &certs, &[PEBBLE_IMAGE]).await?;

        let admin = hex(&rand::random::<[u8; 24]>());
        let secret_key = BASE64_STANDARD.encode(rand::random::<[u8; 32]>());
        run(
            "hub",
            &["--restart", "unless-stopped", "--volumes-from", &format!("{}:ro", container("pebble"))],
            &[
                &self.images.hub,
                "hub",
                "run",
                "--database-url",
                &database("hub"),
                "--admin-token",
                &admin,
                "--secret-key",
                &secret_key,
                "--system-image",
                &self.images.system_name(),
                "--acme-directory",
                "https://pebble:14000/dir",
                "--acme-ca",
                &format!("{PEBBLE_CERTS}/pebble.minica.pem"),
            ],
        )
        .await?;
        let ca = log_in(access, timeouts, &admin).await?;

        for (i, (cluster, address)) in self.managers.iter().enumerate() {
            access.cli(&["clusters", "create", cluster, "--label", &format!("name={cluster}")]).await?;
            let token = join_token(access, &["--kind", "manager", "--cluster", cluster]).await?;
            let (_, port) = address.rsplit_once(':').context("a Manager's address has a port")?;
            let store = if i == 0 { format!(" --database-url '{}'", database("c1")) } else { String::new() };
            run(
                &format!("manager-{cluster}"),
                &["--restart", "unless-stopped", "--entrypoint", "sh", "-v", "/etc/atellar"],
                &[
                    &self.images.manager,
                    "-c",
                    &format!(
                        "{{ [ -f /etc/atellar/manager.json ] || atellar manager join --hub {} --token {token} --ca-cert-hash {ca}; }} \
                         && exec atellar manager run --listen :{port} --advertise {address}{store}",
                        self.hub
                    ),
                ],
            )
            .await?;
        }
        println!("control plane runs");
        Ok(())
    }

    /// Replaces the Hub, then the Managers, by those of `images`. They go on with
    /// the flags, credentials and databases of the old ones.
    pub async fn upgrade(&self, access: &impl Access, timeouts: Timeouts) -> Result<()> {
        let flags = self.replace(access, "hub", &self.images.hub).await?;
        let admin = flags.iter().skip_while(|f| *f != "--admin-token").nth(1).context("no admin token")?;
        log_in(access, timeouts, admin).await?;
        for (cluster, _) in &self.managers {
            self.replace(access, &format!("manager-{cluster}"), &self.images.manager).await?;
        }
        println!("control plane upgraded");
        Ok(())
    }

    /// Runs `image` in place of a part's container and returns its command.
    async fn replace(&self, access: &impl Access, name: &str, image: &str) -> Result<Vec<String>> {
        let docker = async |args: &[&str]| anyhow::Ok(check(&mut access.docker(args)?).await?.out);
        let (new, old) = (container(name), container(&format!("{name}-old")));
        let get = "[{{json .Config.Entrypoint}},{{json .Config.Cmd}}]";
        let found = docker(&["inspect", "-f", get, &new]).await?;
        let [entrypoint, mut command]: [Vec<String>; 2] = serde_json::from_str(&found)?;
        if let Some(flag) = command.iter().position(|f| f == "--system-image") {
            command[flag + 1] = self.images.system_name();
        }
        docker(&["stop", &new]).await?;
        docker(&["rename", &new, &old]).await?;
        let network = (self.network)(name);
        let mut options: Vec<&str> = network.iter().map(String::as_str).collect();
        options.extend(["--restart", "unless-stopped", "--volumes-from", &old, "--entrypoint", &entrypoint[0]]);
        let args: Vec<&str> = [image].into_iter().chain(command.iter().map(String::as_str)).collect();
        run_container(access, name, &options, &args).await?;
        docker(&["rm", &old]).await?;
        Ok(command)
    }

    /// Admits every worker into its cluster and waits until all are ready.
    /// `then` runs on each worker after the join.
    pub async fn join_workers(&self, access: &impl Access, timeouts: Timeouts, then: &str) -> Result<()> {
        let ca = ca_hash(access).await?;
        try_join_all(TOPOLOGY.workers().map(async |node| {
            let (_, manager) = self.managers.iter().find(|m| m.0 == node.cluster).context("no Manager")?;
            let token = join_token(access, &["--cluster", &node.cluster]).await?;
            let mut join = format!(
                "atellar agent join --manager {manager} --token {token} --ca-cert-hash {ca} --name {}",
                node.name
            );
            for (label, set) in [("relay", node.relay), ("ingress", node.ingress)] {
                if set {
                    join += &format!(" --label atellar.io/{label}=true");
                }
            }
            access.must(&node.name, &format!("{join}{then}")).await
        }))
        .await?;
        let ready = async || {
            let nodes = access.objects(&["nodes", "list"]).await?;
            let ready = nodes.iter().filter(|n| n["status"]["state"] == "NODE_STATE_READY").count();
            ensure!(ready == TOPOLOGY.workers().count(), "{ready} nodes are ready");
            Ok(Some(()))
        };
        timeouts.until("all nodes ready", 300, ready).await?;
        access.status().await
    }
}

async fn join_token(access: &impl Access, args: &[&str]) -> Result<String> {
    let out = access.cli(&[&["join-tokens", "create"], args].concat()).await?;
    let mut words = out.split_whitespace();
    words.find(|w| *w == "--token");
    words.next().map(str::to_owned).with_context(|| format!("no token in {out}"))
}

/// Logs the operator CLI in at the Hub and returns the hash of its CA.
async fn log_in(access: &impl Access, timeouts: Timeouts, admin: &str) -> Result<String> {
    let ca = timeouts.until("the Hub's CA", 180, async || ca_hash(access).await.map(Some)).await?;
    let login = ["login", "--hub", "127.0.0.1:7440", "--token", admin, "--ca-cert-hash", &ca, "--name", "e2e"];
    timeouts.until("login", 180, async || access.cli(&login).await.map(Some)).await?;
    Ok(ca)
}

/// The Hub logs the hash of its CA when it starts.
async fn ca_hash(access: &impl Access) -> Result<String> {
    let logs = check(&mut access.docker(&["logs", &container("hub")])?).await?;
    find_ca_hash(&(logs.out + &logs.err)).context("the Hub has not logged its CA hash")
}

fn find_ca_hash(logs: &str) -> Option<String> {
    let mut hashes = logs.match_indices("sha256:").filter_map(|(at, prefix)| logs.get(at..at + prefix.len() + 64));
    hashes.find(|h| h["sha256:".len()..].bytes().all(|b| b.is_ascii_hexdigit())).map(str::to_owned)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ca_hash_in_every_log_format() {
        let hash = format!("sha256:{}", "0123456789abcdef".repeat(4));
        for (logs, want) in [
            (format!("INFO hub ca={hash} addr=:7440\n"), Some(&hash)),
            (format!("INFO hub ca=\"{hash}\""), Some(&hash)),
            (format!("image=x@sha256:short\nca={hash}"), Some(&hash)),
            ("INFO starting".to_owned(), None),
            ("ca=sha256:012".to_owned(), None),
        ] {
            assert_eq!(find_ca_hash(&logs).as_ref(), want, "{logs}");
        }
    }
}
