//! The checks of what happens when something fails: how fast it heals, that
//! nothing else is disturbed, and that a replica never runs twice.

use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use tokio::time::Instant;

use super::{NS, Suite, WEB_IMAGE};
use crate::deploy::{Access, container};
use crate::process::check;
use crate::topology::TOPOLOGY;

/// Longer than a node may run containers without the Manager on its own (40 s)
/// and than its containers wait for their replacement (60 s).
const LONGER_THAN_A_LEASE: Duration = Duration::from_secs(80);

/// What a node loses, as an nftables table of its own. SSH stays, so the checks
/// see what the node does.
const EVERYTHING: &str = "chain in { type filter hook input priority 0; tcp dport 22 accept; iif != lo drop; }; \
                          chain out { type filter hook output priority 0; tcp sport 22 accept; oif != lo drop; };";
const ITS_MANAGER: &str = "chain out { type filter hook output priority 0; tcp dport 7441-7443 drop; };";

impl<A: Access> Suite<'_, A> {
    /// The running containers of a node with their processes.
    async fn tasks(&self, node: &str) -> Result<BTreeSet<String>> {
        let tasks = self.access.must(node, "ctr -n atellar tasks ls").await?;
        // The width of the columns depends on all of them.
        let words = |line: &str| line.split_whitespace().collect::<Vec<_>>().join(" ");
        Ok(tasks.lines().filter(|l| l.contains("RUNNING")).map(words).collect())
    }

    pub(super) async fn all_tasks(&self) -> Result<Vec<BTreeSet<String>>> {
        let mut all = Vec::new();
        for node in TOPOLOGY.workers() {
            all.push(self.tasks(&node.name).await?);
        }
        Ok(all)
    }

    /// Waits until a node is in one of these states and returns how long it took.
    async fn node_is(&self, node: &str, states: &[&str]) -> Result<f64> {
        let start = Instant::now();
        let is = async || {
            let nodes = self.access.objects(&["nodes", "get", node]).await?;
            let status = &nodes.first().context("no node")?["status"];
            ensure!(status["state"].as_str().is_some_and(|s| states.contains(&s)), "{node}: {status}");
            Ok(Some(()))
        };
        self.timeouts.until(&format!("{node} {states:?}"), 90, is).await?;
        Ok(start.elapsed().as_secs_f64())
    }

    async fn cut(&self, node: &str, what: &str) -> Result<()> {
        self.access.must(node, &format!("nft 'table inet e2e_cut {{ {what} }}'")).await.map(drop)
    }

    async fn reconnect(&self, node: &str) -> Result<()> {
        self.access.must(node, "nft delete table inet e2e_cut").await?;
        self.node_is(node, &["NODE_STATE_READY"]).await.map(drop)
    }

    /// Runs a Deployment of one container in the third cluster and returns the
    /// node it runs on and the other one.
    async fn movable(&self) -> Result<(&'static str, &'static str)> {
        let what = ["deployments", "create", "moving", "-n", NS, "--image", WEB_IMAGE, "--label", "app=moving"];
        let run = ["--cluster-selector", "name=c3", "--command", "sleep", "--args", "infinity"];
        self.create(&[&what[..], &run].concat()).await?;
        let mut nodes = [("c3-w1", "c3-w2"), ("c3-w2", "c3-w1")].into_iter().cycle();
        let runs = async || {
            let (node, other) = nodes.next().expect("endless");
            Ok(self.moving_on(node).await?.then_some((node, other)))
        };
        self.timeouts.until("the container that moves", 120, runs).await
    }

    async fn moving_on(&self, node: &str) -> Result<bool> {
        Ok(self.tasks(node).await?.iter().any(|t| t.contains("_moving-")))
    }

    /// Waits until the lost node's container runs on `other`, and until only
    /// that one is left after the node came back.
    async fn moves(&self, node: &str, other: &str, watch: bool) -> Result<()> {
        let start = Instant::now();
        let not_ready = self.node_is(node, &["NODE_STATE_NOT_READY", "NODE_STATE_LOST"]).await?;
        let mut stopped = None;
        let end = start + self.timeouts.stretch(180);
        // The replacement is looked for first: if it runs and the old one still
        // does afterwards, both ran at once.
        while !self.moving_on(other).await? {
            if watch && stopped.is_none() && !self.moving_on(node).await? {
                stopped = Some(start.elapsed().as_secs_f64());
            }
            ensure!(Instant::now() < end, "nothing replaced the container");
        }
        ensure!(!watch || !self.moving_on(node).await?, "two copies run");
        let stopped = stopped.map_or(String::new(), |s| format!(", fenced after {s:.1}s"));
        println!(
            "      not ready after {not_ready:.1}s{stopped}, replaced after {:.1}s",
            start.elapsed().as_secs_f64()
        );
        Ok(())
    }

    async fn one_copy(&self, node: &str, other: &str) -> Result<()> {
        let runs = async || anyhow::Ok((self.moving_on(node).await?, self.moving_on(other).await?));
        self.timeouts.until("one copy", 30, async || Ok((runs().await? == (false, true)).then_some(()))).await?;
        self.access.cli(&["deployments", "delete", "moving", "-n", NS]).await?;
        // The next check must not take it for its own.
        self.timeouts.until("its end", 30, async || Ok((runs().await? == (false, false)).then_some(()))).await
    }

    pub(super) async fn node_dies(&self) -> Result<()> {
        let (node, other) = self.movable().await?;
        self.access.kill(node).await?;
        let moved = self.moves(node, other, false).await;
        self.access.boot(node).await?;
        self.node_is(node, &["NODE_STATE_READY"]).await?;
        moved?;
        self.one_copy(node, other).await
    }

    pub(super) async fn node_cut_off(&self) -> Result<()> {
        let (node, other) = self.movable().await?;
        self.cut(node, EVERYTHING).await?;
        let moved = self.moves(node, other, true).await;
        self.reconnect(node).await?;
        moved?;
        self.one_copy(node, other).await
    }

    /// Its peers speak for the node, so nothing stops, moves or starts again.
    pub(super) async fn manager_cut_off(&self) -> Result<()> {
        let node = "c3-w1";
        let before = self.tasks(node).await?;
        self.cut(node, ITS_MANAGER).await?;
        let goes_on = async {
            self.node_is(node, &["NODE_STATE_NOT_READY"]).await?;
            tokio::time::sleep(LONGER_THAN_A_LEASE).await;
            self.node_is(node, &["NODE_STATE_NOT_READY"]).await?;
            self.reaches("c3-w2", node).await
        };
        let result = goes_on.await;
        self.reconnect(node).await?;
        result?;
        let after = self.tasks(node).await?;
        ensure!(before == after, "before {before:?}, after {after:?}");
        Ok(())
    }

    /// Restarts the Hub and the Managers, then takes them and PostgreSQL away
    /// for longer than nodes may run without a Manager on their own.
    pub(super) async fn control_plane_fails(&self) -> Result<()> {
        let managers = TOPOLOGY.clusters().into_iter().map(|c| container(&format!("manager-{c}")));
        let parts: Vec<String> = [container("postgres"), container("hub")].into_iter().chain(managers).collect();
        let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
        let docker =
            async |verb: &str, parts: &[&str]| check(&mut self.access.docker(&[&[verb], parts].concat())?).await;
        let before = self.all_tasks().await?;

        for down in [Duration::ZERO, LONGER_THAN_A_LEASE] {
            if down.is_zero() {
                docker("restart", &parts[1..]).await?;
            } else {
                docker("stop", &parts).await?;
                tokio::time::sleep(down).await;
                docker("start", &parts).await?;
            }
            // The states are those from before until the Managers are back.
            let new = format!("after-{}", down.as_secs());
            let what = ["containers", "create", &new, "-n", NS, "--image", WEB_IMAGE, "--cluster-selector", "name=c1"];
            let create = async || {
                self.create(&[&what[..], &["--command", "sleep", "--args", "infinity"]].concat()).await?;
                Ok(Some(()))
            };
            self.timeouts.until("the Hub", 60, create).await?;
            self.running(NS, &new, 120).await?;
            for node in TOPOLOGY.workers() {
                self.node_is(&node.name, &["NODE_STATE_READY"]).await?;
                // The DNS server of every node follows its Manager again, too.
                let resolves = async || {
                    let r = self.in_web(NS, &node.name, "", &format!("nslookup {new}.atellar.internal")).await?;
                    ensure!(r.ok(), "{}{}", r.out, r.err);
                    Ok(Some(()))
                };
                self.timeouts.until(&format!("{new} on {}", node.name), 60, resolves).await?;
            }
            self.access.cli(&["containers", "delete", &new, "-n", NS]).await?;
            for ((node, before), after) in TOPOLOGY.workers().zip(&before).zip(self.all_tasks().await?) {
                let gone: Vec<_> = before.difference(&after).collect();
                ensure!(gone.is_empty(), "{} lost {gone:?} while they were down for {down:?}", node.name);
            }
        }
        Ok(())
    }

    /// An image that nobody can pull: the old containers go on, and the
    /// Deployment returns to the revision that worked.
    pub(super) async fn broken_rollout(&self) -> Result<()> {
        let what = ["deployments", "create", "rolling", "-n", NS, "--image", WEB_IMAGE, "--replicas", "2"];
        let deadline = self.seconds(20).to_string();
        let run = ["--cluster-selector", "name=c1", "--readiness-probe", "tcp:8080", "--progress-deadline", &deadline];
        let serve = ["--label", "app=rolling", "--command", "httpd", "--args=-f,-p,8080"];
        self.create(&[&what[..], &run, &serve].concat()).await?;
        let status = async || {
            let found = self.access.objects(&["deployments", "get", "rolling", "-n", NS]).await?;
            found.into_iter().next().context("no deployment")
        };
        let ready = async || {
            let found = self.access.objects(&["containers", "list", "-n", NS, "-l", "app=rolling"]).await?;
            let ready = found.iter().filter(|c| c["status"]["ready"] == true);
            anyhow::Ok(ready.map(|c| c["meta"]["name"].to_string()).collect::<BTreeSet<_>>())
        };
        let complete = |d: &Value| d["status"]["rollout"] == "ROLLOUT_STATE_COMPLETE";
        self.timeouts.until("the first rollout", 120, async || Ok(complete(&status().await?).then_some(()))).await?;
        let old = ready().await?;
        ensure!(old.len() == 2, "{old:?} are ready");

        let start = Instant::now();
        self.access.cli(&["deployments", "set-image", "rolling", "docker.io/library/busybox:none", "-n", NS]).await?;
        let returned = async || {
            let now = ready().await?;
            if !now.is_superset(&old) {
                bail!("{now:?} are ready of {old:?}");
            }
            let d = status().await?;
            Ok((d["status"]["rolledBackFrom"].is_string() && complete(&d)).then_some(()))
        };
        self.timeouts.until("the rollback", 90, returned).await?;
        ensure!(ready().await? == old, "the old containers did not go on");
        let events = self.access.objects(&["events", "list", "-n", NS]).await?;
        ensure!(events.iter().any(|e| e["reason"] == "RolledBack"), "no event says so");
        println!("      returned after {:.1}s", start.elapsed().as_secs_f64());
        self.access.cli(&["deployments", "delete", "rolling", "-n", NS]).await.map(drop)
    }

    pub(super) async fn network_repaired(&self) -> Result<()> {
        let table = ("nft delete table inet atellar", "nft list table inet atellar");
        // On Docker the node's own interfaces are veths, too.
        let veth = "$(ip -o link show type veth | sed -n 's/^[0-9]*: \\(atl[^@:]*\\).*/\\1/p' | head -n 1)";
        let veth = (format!("v={veth}; ip link del $v"), "ip link show $v");
        for (delete, there) in [table, (&veth.0, veth.1)] {
            let took = self
                .access
                .must(
                    "c1-w1",
                    &format!(
                        "now() {{ cut -d ' ' -f 1 /proc/uptime; }}; {delete} && start=$(now) && \
                         timeout {} sh -c \"until {there} >/dev/null 2>&1; do sleep 0.02; done\" && echo $start $(now)",
                        self.seconds(5)
                    ),
                )
                .await
                .with_context(|| delete.to_owned())?;
            let times: Vec<f64> = took.split(' ').filter_map(|t| t.parse().ok()).collect();
            println!("      {delete}: back after {:.2}s", times[1] - times[0]);
        }
        self.reaches("c1-w2", "c1-w1").await?;
        self.reaches("c1-w1", "c2-w1").await
    }

    /// The time from the start of a CLI command to its effect on a node.
    pub(super) async fn changes_are_fast(&self) -> Result<()> {
        const NODE: &str = "c1-w1";
        let place = ["--cluster-selector", "name=c1", "--node-selector", "e2e/node=c1-w1", "--label", "app=fast"];
        let deployment = ["deployments", "create", "fast", "-n", NS, "--image", WEB_IMAGE, "--mount-config", "/c=fast"];
        let run = ["--command", "sh", "--args=-c,echo up; exec sleep infinity"];
        let container = [&deployment[..], &place, &run].concat();
        let steps: [(&str, &[&str], &str); 3] = [
            ("a container", &container, "grep -qs up /var/log/atellar/containers/e2e/fast-*.log"),
            (
                "a Config",
                &["configs", "set", "fast", "-n", NS, "key=second"],
                "grep -rqs second /run/atellar/containers/e2e_fast-*",
            ),
            (
                "a Service",
                &["services", "create", "fast", "-n", NS, "--selector", "app=fast", "--port", "4811:8080"],
                "nft list table inet atellar | grep -qw 4811",
            ),
        ];
        self.access.cli(&["configs", "set", "fast", "-n", NS, "key=first"]).await?;
        self.access.must(NODE, "rm -f /var/log/atellar/containers/e2e/fast-*").await?;
        for (what, command, there) in steps {
            let start = Instant::now();
            let wait = format!(
                "end=$(($(date +%s) + {})); until {there}; do [ $(date +%s) -lt $end ] || exit 1; sleep 0.02; done",
                self.seconds(5)
            );
            let (changed, arrived) = tokio::join!(self.access.cli(command), self.access.must(NODE, &wait));
            changed?;
            arrived.with_context(|| format!("{what} on {NODE}"))?;
            println!("      {what}: {:.2}s", start.elapsed().as_secs_f64());
        }
        for kind in ["services", "deployments", "configs"] {
            self.access.cli(&[kind, "delete", "fast", "-n", NS]).await?;
        }
        Ok(())
    }
}
