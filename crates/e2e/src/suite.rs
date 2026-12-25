//! The end-to-end checks, run against any topology through its [`Access`].
//! Containers are pinned to workers by a node label, so every kind of path
//! (same node, same segment, direct WireGuard, hole punched, relayed, other
//! cluster) carries real traffic.

mod failures;
mod traffic;

pub use traffic::{load, undisturbed};

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures::future::join_all;
use serde_json::Value;
use tokio::time::Instant;

use crate::deploy::{Access, NatMode};
use crate::process::{Output, Timeouts};
use crate::topology::{Node, TOPOLOGY};

/// Image of the test servers, pulled by the nodes from Docker Hub.
pub const WEB_IMAGE: &str = "busybox:1.37";

const NS: &str = "e2e";
const PRIVATE: &str = "e2e-private";
/// A Default namespace that no AccessGrant names.
const OTHER: &str = "e2e-other";
/// Its containers run in gVisor.
const SANDBOXED: &str = "e2e-gvisor";

/// An ingress of a user: it fetches the page of the Service that the path of a
/// request or a UDP packet names, and answers with the address of the client
/// and the page.
const PROXY: &str = concat!(
    r#"--args=export TCP='read -r _ path _; while read -r l && [ ${#l} -gt 1 ]; do :; done; "#,
    r#"printf "HTTP/1.0 200 OK\r\n\r\n"; echo "${TCPREMOTEADDR%:*} $(wget -qO- -T 5 http://${path#/}/)"'; "#,
    r#"for p in 80 $(seq 20000 20009); do tcpsvd 0 $p sh -c "$TCP" & done; "#,
    r#"exec udpsvd 0 443 sh -c 'echo "${UDPREMOTEADDR%:*} $(wget -qO- -T 5 http://$(head -n 1)/)"'"#,
);
/// The Services it is asked for: a public one and one that an AccessGrant opens.
const PROXIED: [&str; 2] = ["web.e2e.atellar.internal", "web.e2e-private.atellar.internal"];

/// Runs the checks whose name contains `only`, one after the other, and fails
/// if any of them failed. The setup is idempotent, so the suite can be rerun.
pub async fn run(access: &impl Access, timeouts: Timeouts, only: &str) -> Result<()> {
    let start = Instant::now();
    let suite = Suite::new(access, timeouts).await?;
    println!("ok    {:7.1}s  setup", start.elapsed().as_secs_f64());

    let mut failed = 0;
    let mut ran = 0;
    // Each check is a line here, so its future only runs when it is selected.
    macro_rules! checks {
        ($($name:literal => $check:ident,)*) => {$(
            if $name.contains(only) {
                let start = Instant::now();
                let result = suite.$check().await;
                let seconds = start.elapsed().as_secs_f64();
                ran += 1;
                match result {
                    Ok(()) => println!("ok    {seconds:7.1}s  {}", $name),
                    Err(e) => {
                        failed += 1;
                        println!("FAIL  {seconds:7.1}s  {}\n{e:#}", $name);
                    }
                }
            }
        )*};
    }
    checks! {
        "every node is ready" => nodes_ready,
        "containers reach each other across every path" => every_path,
        "a Service name balances over its backends" => service_balances,
        "container names resolve" => container_names,
        "a Private namespace is isolated" => private_isolated,
        "an AccessGrant opens a Private Service to its sources only" => access_grant,
        "containers reach the internet" => internet,
        "an HTTP Ingress serves HTTPS with an ACME certificate on every ingress node" => http_ingress,
        "a TCP Ingress forwards a public port" => tcp_ingress,
        "a proxy of a user serves its public ports" => own_proxy,
        "containers in gVisor use the same network" => gvisor,
        "a pair behind two cone NATs hole punches" => hole_punch,
        "a symmetric NAT falls back to a relay" => relay,
        "changes reach the nodes at once" => changes_are_fast,
        "a deleted nftables table and veth are repaired" => network_repaired,
        "a broken rollout returns" => broken_rollout,
        "a node cut off from its Manager only goes on" => manager_cut_off,
        "the containers of a dead node move" => node_dies,
        "a node cut off from everything stops its containers before others run" => node_cut_off,
        "an outage of the control plane restarts nothing" => control_plane_fails,
    }
    println!("{} of {ran} checks passed in {:.0}s", ran - failed, start.elapsed().as_secs_f64());
    ensure!(ran > 0, "no check contains {only:?}");
    ensure!(failed == 0, "{failed} checks failed");
    Ok(())
}

struct Suite<'a, A> {
    access: &'a A,
    timeouts: Timeouts,
    /// Address of every worker's test server.
    ips: HashMap<&'static str, String>,
    /// Numbers the processes started in containers.
    execs: Cell<u32>,
}

/// The name of the test server on a worker.
fn web(node: &str) -> String {
    format!("web-{node}")
}

/// The answer of any test server.
fn from_web(output: &Output) -> bool {
    output.ok() && output.out.starts_with("web-")
}

impl<'a, A: Access> Suite<'a, A> {
    async fn new(access: &'a A, timeouts: Timeouts) -> Result<Self> {
        let mut suite = Self { access, timeouts, ips: HashMap::new(), execs: Cell::new(0) };
        suite.setup().await.context("setup")?;
        Ok(suite)
    }

    async fn setup(&mut self) -> Result<()> {
        for node in TOPOLOGY.workers() {
            self.access.cli(&["nodes", "label", &node.name, &format!("e2e/node={}", node.name)]).await?;
        }
        self.create(&["namespaces", "create", NS]).await?;
        let private = ["--type", "private", "--cidr", "10.200.0.0/16,fd00:200::/48"];
        let services = ["--service-cidr", "10.201.0.0/16,fd00:201::/108"];
        self.create(&[&["namespaces", "create", PRIVATE], &private[..], &services].concat()).await?;
        for node in TOPOLOGY.workers() {
            self.run_web(NS, node).await?;
        }
        self.create(&["namespaces", "create", OTHER]).await?;
        for namespace in [PRIVATE, OTHER] {
            self.run_web(namespace, TOPOLOGY.node("c1-w1")?).await?;
        }
        for node in TOPOLOGY.workers() {
            let ip = self.running(NS, &web(&node.name), 300).await?;
            self.ips.insert(&node.name, ip);
        }
        Ok(())
    }

    /// Runs a create command; an object left from an earlier run is fine.
    async fn create(&self, args: &[&str]) -> Result<()> {
        match self.access.cli(args).await {
            Err(e) if !e.to_string().contains("already_exists") => Err(e),
            _ => Ok(()),
        }
    }

    async fn run_web(&self, namespace: &str, node: &Node) -> Result<()> {
        let name = web(&node.name);
        let cluster = format!("name={}", node.cluster);
        let selector = format!("e2e/node={}", node.name);
        let on = format!("on={}", node.name);
        let serve = "--args=mkdir -p /www; hostname > /www/index.html; httpd -p 8081 -h /www; \
                     exec httpd -f -p 8080 -h /www";
        let what = ["containers", "create", &name, "-n", namespace, "--image", WEB_IMAGE];
        let labels = ["--label", "app=web", "--label", &on];
        let place = ["--cluster-selector", &cluster, "--node-selector", &selector];
        self.create(&[&what[..], &labels, &place, &["--command", "sh", "--args=-c", serve]].concat()).await
    }

    /// Waits until a container runs and returns its IPv4 address.
    async fn running(&self, namespace: &str, name: &str, seconds: u64) -> Result<String> {
        let what = format!("{namespace}/{name} running");
        self.timeouts
            .until(&what, seconds, async || {
                let containers = self.access.objects(&["containers", "get", name, "-n", namespace]).await?;
                let status = &containers.first().context("no container")?["status"];
                ensure!(status["phase"] == "CONTAINER_PHASE_RUNNING", "{status}");
                Ok(status["ipv4"].as_str().map(str::to_owned))
            })
            .await
    }

    /// Runs wget in the test server of a worker.
    async fn fetch(&self, namespace: &str, node: &str, url: &str) -> Result<Output> {
        self.in_web(namespace, node, "", &format!("wget -qO- -T {} {url}", self.seconds(5))).await
    }

    /// Runs a command in the test server of a worker.
    async fn in_web(&self, namespace: &str, node: &str, options: &str, command: &str) -> Result<Output> {
        self.execs.set(self.execs.get() + 1);
        let id = format!("t{}-{}", std::process::id(), self.execs.get());
        let container = format!("{namespace}_{}", web(node));
        let exec = format!("ctr -n atellar tasks exec {options} --exec-id {id} {container} {command}");
        self.access.exec(node, &exec).await
    }

    /// Runs curl on a client of the public network.
    async fn curl(&self, args: &str) -> Result<Output> {
        self.access.exec("nat-a", &format!("curl -s --max-time {} {args}", self.seconds(5))).await
    }

    fn seconds(&self, seconds: u64) -> u64 {
        self.timeouts.stretch(seconds).as_secs().max(1)
    }

    async fn nodes_ready(&self) -> Result<()> {
        let nodes = self.access.objects(&["nodes", "list"]).await?;
        let names: BTreeSet<&str> = nodes.iter().filter_map(|n| n["meta"]["name"].as_str()).collect();
        let want: BTreeSet<&str> = TOPOLOGY.workers().map(|n| n.name.as_str()).collect();
        ensure!(nodes.len() == want.len() && names == want, "nodes are {names:?}");
        for node in &nodes {
            ensure!(node["status"]["state"] == "NODE_STATE_READY", "{node}");
        }
        Ok(())
    }

    /// Pairs behind two NATs may still be hole punching; after its timeout (30s)
    /// the Manager falls back to a relay, so failing pairs are retried.
    async fn every_path(&self) -> Result<()> {
        let names: Vec<&str> = TOPOLOGY.workers().map(|n| n.name.as_str()).collect();
        let mut pending: Vec<(&str, &str)> = names.iter().flat_map(|a| names.iter().map(|b| (*a, *b))).collect();
        let end = Instant::now() + self.timeouts.stretch(90);
        loop {
            let tries = pending.iter().map(async |(a, b)| match self.reaches(a, b).await {
                Ok(()) => None,
                Err(e) => Some(((*a, *b), format!("{e:#}"))),
            });
            let failures: Vec<_> = join_all(tries).await.into_iter().flatten().collect();
            if failures.is_empty() {
                return Ok(());
            }
            if Instant::now() >= end {
                bail!("{}", failures.into_iter().map(|f| f.1).collect::<Vec<_>>().join("\n"));
            }
            pending = failures.into_iter().map(|f| f.0).collect();
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    /// The test server of worker `a` gets the page of worker `b`'s.
    async fn reaches(&self, a: &str, b: &str) -> Result<()> {
        let r = self.fetch(NS, a, &format!("http://{}:8080/", self.ips[b])).await?;
        ensure!(r.ok() && r.out == web(b), "{a} -> {b}: {}{}", r.out, r.err);
        Ok(())
    }

    /// The Service of a namespace's test servers.
    async fn create_service(&self, namespace: &str) -> Result<()> {
        self.create(&["services", "create", "web", "-n", namespace, "--selector", "app=web", "--port", "80:8080"]).await
    }

    async fn service_balances(&self) -> Result<()> {
        self.create_service(NS).await?;
        let mut seen = BTreeSet::new();
        self.timeouts
            .until("answers of two backends", 120, async || {
                let r = self.fetch(NS, "c3-w2", "http://web/").await?;
                ensure!(from_web(&r), "{}{}", r.out, r.err);
                seen.insert(r.out);
                Ok((seen.len() >= 2).then_some(()))
            })
            .await
    }

    async fn container_names(&self) -> Result<()> {
        let r = self.fetch(NS, "c1-w2", &format!("http://{}:8080/", web("c2-w1"))).await?;
        ensure!(r.out == web("c2-w1"), "{}{}", r.out, r.err);
        Ok(())
    }

    /// Socket hooks do not see gVisor's sockets, so its way to a Service is DNAT.
    async fn gvisor(&self) -> Result<()> {
        self.create(&["namespaces", "create", SANDBOXED, "--runtime-class", "gvisor"]).await?;
        let (here, there) = ("c1-w1", "c2-w1");
        for node in [here, there] {
            self.run_web(SANDBOXED, TOPOLOGY.node(node)?).await?;
        }
        let ip = self.running(SANDBOXED, &web(there), 180).await?;
        self.running(SANDBOXED, &web(here), 180).await?;
        let kernel = self.in_web(SANDBOXED, here, "", "cat /proc/version").await?;
        ensure!(kernel.ok() && kernel.out.contains("gvisor"), "not in gVisor: {}{}", kernel.out, kernel.err);

        // One of them has to work after a crash, too.
        let crash = format!("ctr -n atellar tasks kill -s KILL {SANDBOXED}_{}", web(there));
        self.access.must(there, &crash).await?;
        self.timeouts
            .until("the restart of the crashed container", 60, async || {
                let containers = self.access.objects(&["containers", "get", &web(there), "-n", SANDBOXED]).await?;
                let status = &containers.first().context("no container")?["status"];
                let again = status["restarts"].as_i64() > Some(0) && status["phase"] == "CONTAINER_PHASE_RUNNING";
                Ok(again.then_some(()))
            })
            .await?;

        for namespace in [NS, SANDBOXED] {
            self.create_service(namespace).await?;
        }
        for (namespace, url) in [
            (SANDBOXED, format!("http://{ip}:8080/")),
            (SANDBOXED, format!("http://{}:8080/", web(there))),
            (SANDBOXED, "http://web/".to_owned()),
            (SANDBOXED, format!("http://web.{NS}/")),
            (NS, format!("http://web.{SANDBOXED}/")),
        ] {
            self.timeouts
                .until(&format!("{namespace} -> {url}"), 30, async || {
                    let r = self.fetch(namespace, here, &url).await?;
                    ensure!(from_web(&r), "{}{}", r.out, r.err);
                    Ok(Some(()))
                })
                .await?;
        }
        Ok(())
    }

    async fn private_isolated(&self) -> Result<()> {
        self.running(PRIVATE, &web("c1-w1"), 180).await?;
        // Without this, any other failure would look like isolation.
        self.timeouts
            .until("the private container's own server", 30, async || {
                let own = self.fetch(PRIVATE, "c1-w1", "http://127.0.0.1:8080/").await?;
                ensure!(own.ok() && own.out == web("c1-w1"), "{}{}", own.out, own.err);
                Ok(Some(()))
            })
            .await?;
        let r = self.fetch(PRIVATE, "c1-w1", &format!("http://{}:8080/", self.ips["c2-w1"])).await?;
        ensure!(!r.ok(), "reached {}", r.out);
        Ok(())
    }

    /// Two grants open the Private container of c1-w1 to a container of another
    /// node and to one of another cluster. The others know its addresses, too.
    async fn access_grant(&self) -> Result<()> {
        const URL: &str = "http://web.e2e-private.atellar.internal/";
        self.running(OTHER, &web("c1-w1"), 180).await?;
        self.create_service(PRIVATE).await?;
        let friends = ["c1-w2", "c2-w1"];
        for friend in friends {
            let (name, on) = (format!("to-{friend}"), format!("on={friend}"));
            let from = ["--from", NS, "--from-selector", &on, "--service", "web"];
            self.create(&[&["access-grants", "create", &name, "-n", PRIVATE], &from[..]].concat()).await?;
        }
        for friend in friends {
            self.timeouts
                .until("the granted Service", 60, async || {
                    let r = self.fetch(NS, friend, URL).await?;
                    ensure!(r.ok() && r.out == web("c1-w1"), "{friend}: {}{}", r.out, r.err);
                    Ok(Some(()))
                })
                .await?;
        }
        let own = self.fetch(PRIVATE, "c1-w1", "http://127.0.0.1:8081/").await?;
        ensure!(own.ok(), "the other port is not open: {}", own.err);

        let status = async |kind: &str, name: &str, field: &str| {
            let found = self.access.objects(&[kind, "get", name, "-n", PRIVATE]).await?;
            let address = found.first().and_then(|o| o["status"][field].as_str()).filter(|a| !a.is_empty());
            address.map(str::to_owned).with_context(|| format!("no {field}"))
        };
        let alias = status("containers", &web("c1-w1"), "aliasIpv4").await?;
        let alias6 = status("containers", &web("c1-w1"), "aliasIpv6").await?;
        let vip = status("services", "web", "grantedIpv4").await?;
        let (alias, alias6, vip) =
            (format!("http://{alias}:8080/"), format!("http://[{alias6}]:8080/"), format!("http://{vip}/"));
        for url in [&alias, &alias6, &vip] {
            let r = self.fetch(NS, "c1-w2", url).await?;
            ensure!(r.ok(), "{url} from c1-w2: {}", r.err);
        }
        let other_port = alias.replace(":8080", ":8081");
        let reverse = format!("http://{}:8080/", self.ips["c1-w2"]);
        let mut refused =
            vec![(NS, "c1-w2", other_port.as_str()), (PRIVATE, "c1-w1", &reverse), (PRIVATE, "c1-w1", &alias)];
        for (namespace, node) in [(NS, "c1-w1"), (NS, "c3-w1"), (OTHER, "c1-w1")] {
            refused.extend([URL, &alias, &alias6, &vip].map(|url| (namespace, node, url)));
        }
        self.unreachable(&refused).await?;

        self.access.cli(&["access-grants", "delete", "to-c1-w2", "-n", PRIVATE]).await?;
        self.timeouts
            .until(
                "the end of the grant",
                10,
                async || Ok((!self.fetch(NS, "c1-w2", &alias).await?.ok()).then_some(())),
            )
            .await?;
        self.unreachable(&[URL, &alias6, &vip].map(|url| (NS, "c1-w2", url))).await?;
        let r = self.fetch(NS, "c2-w1", URL).await?;
        ensure!(r.ok(), "the other grant ended, too: {}", r.err);
        Ok(())
    }

    /// A proxy as an ordinary Deployment on the only public node.
    async fn own_proxy(&self) -> Result<()> {
        const NODE: &str = "c3-w2";
        const PORTS: [&str; 4] =
            ["--public-port=80/tcp", "--public-port=8443:80", "--public-port=443/udp", "--public-port=20000-20009"];
        let (ip, client) = (self.access.node_ip(NODE)?, self.access.node_ip("nat-a")?);
        let deployment = |name: &'static str| {
            let what = ["deployments", "create", name, "-n", NS, "--image", WEB_IMAGE, "--command", "sh"];
            let rest = ["--args=-c", PROXY, "--readiness-probe", "tcp:80", "--cluster-selector", "name=c3"];
            [&what[..], &rest, &PORTS].concat()
        };
        let answers = async |url: String| {
            let r = self.curl(&url).await?;
            ensure!(r.ok() && r.out.starts_with(&format!("{client} web-")), "{url}: {}{}", r.out, r.err);
            Ok(Some(()))
        };
        let url = |port: u16, service: &str| format!("http://{ip}:{port}/{service}");

        self.access.cli(&["nodes", "label", NODE, "atellar.io/public=true"]).await?;
        self.access.cli(&["namespaces", "allow-ports", NS]).await?;
        let refused = self.access.cli(&deployment("refused")).await.err().map(|e| e.to_string()).unwrap_or_default();
        ensure!(refused.contains("may not open public port 80/tcp"), "without permission: {refused:?}");
        let allowed = ["80", "8443", "443/udp", "20000-20999"];
        self.access.cli(&[&["namespaces", "allow-ports", NS], &allowed[..]].concat()).await?;

        for namespace in [NS, PRIVATE] {
            self.create_service(namespace).await?;
        }
        let grant = ["access-grants", "create", "to-proxy", "-n", PRIVATE, "--from", NS];
        self.create(&[&grant[..], &["--from-selector", "app=proxy", "--service", "web"]].concat()).await?;
        self.create(&[&deployment("proxy")[..], &["--label", "app=proxy"]].concat()).await?;

        // TCP, another port of the container, both ends of the range and UDP.
        for service in PROXIED {
            for port in [80, 8443, 20000, 20009] {
                self.timeouts.until("the proxy", 120, async || answers(url(port, service)).await).await?;
            }
            let ask =
                format!("exec 3<>/dev/udp/{ip}/443; echo {service} >&3; timeout {} head -n 1 <&3", self.seconds(5));
            let udp = async || {
                let r = self.access.exec("nat-a", &format!("bash -c '{ask}'")).await?;
                ensure!(r.out.starts_with(&format!("{client} web-")), "udp {service}: {}{}", r.out, r.err);
                Ok(Some(()))
            };
            self.timeouts.until("the proxy over UDP", 30, udp).await?;
        }
        // From containers of the same and of another node.
        for node in [NODE, "c1-w1"] {
            let r = self.fetch(NS, node, &url(80, PROXIED[0])).await?;
            ensure!(r.ok() && r.out.contains(" web-"), "from {node}: {}{}", r.out, r.err);
        }
        let deployments = self.access.objects(&["deployments", "get", "proxy", "-n", NS]).await?;
        let status = &deployments.first().context("no deployment")?["status"];
        ensure!(status["publicAddresses"][0] == ip.as_str(), "{status}");

        // A policy sees the client.
        let policy = ["network-policies", "create", "proxy", "-n", NS, "--selector", "app=proxy"];
        self.create(&[&policy[..], &["--allow-from", "cidr:203.0.113.1/32"]].concat()).await?;
        let closed = async || Ok((!self.curl(&url(80, PROXIED[0])).await?.ok()).then_some(()));
        self.timeouts.until("the policy", 30, &closed).await?;
        self.access.cli(&["network-policies", "delete", "proxy", "-n", NS]).await?;
        self.timeouts.until("the proxy", 30, async || answers(url(80, PROXIED[0])).await).await?;

        // Another one waits for the ports, and an update of the first goes on
        // though its containers cannot run side by side.
        let container = async |label: &str| {
            let found = self.access.objects(&["containers", "list", "-n", NS, "-l", label]).await?;
            ensure!(found.len() == 1, "{} containers with {label}", found.len());
            found.into_iter().next().context("no container")
        };
        self.create(&[&deployment("second")[..], &["--label", "app=second"]].concat()).await?;
        let waits = async || {
            let status = &container("app=second").await?["status"];
            let why = status["message"].as_str().unwrap_or_default();
            Ok(why.contains("is taken by e2e/proxy-").then_some(()))
        };
        self.timeouts.until("the reason of the pending container", 60, waits).await?;
        self.access.cli(&["deployments", "delete", "second", "-n", NS]).await?;
        let old = container("app=proxy").await?;
        let image = format!("docker.io/library/{WEB_IMAGE}");
        self.access.cli(&["deployments", "set-image", "proxy", &image, "-n", NS]).await?;
        let replaced = async || {
            let new = container("app=proxy").await?;
            Ok((new["meta"]["name"] != old["meta"]["name"] && new["status"]["ready"] == true).then_some(()))
        };
        self.timeouts.until("the update", 180, replaced).await?;
        self.timeouts.until("the proxy", 30, async || answers(url(80, PROXIED[0])).await).await?;

        self.access.cli(&["deployments", "delete", "proxy", "-n", NS]).await?;
        self.timeouts.until("closed ports", 60, closed).await
    }

    async fn unreachable(&self, targets: &[(&str, &str, &str)]) -> Result<()> {
        let tries = targets.iter().map(async |(namespace, node, url)| {
            let r = self.fetch(namespace, node, url).await?;
            ensure!(!r.ok(), "{namespace} on {node} reached {url}: {}", r.out);
            Ok(())
        });
        join_all(tries).await.into_iter().collect()
    }

    async fn internet(&self) -> Result<()> {
        let r = self.fetch(NS, "c2-w2", "http://example.com/").await?;
        ensure!(r.ok(), "{}{}", r.out, r.err);
        Ok(())
    }

    async fn http_ingress(&self) -> Result<()> {
        let route = ["--host", "web.e2e.test", "--service", "web", "--service-port", "80"];
        self.create(&[&["ingresses", "create", "web", "-n", NS], &route[..]].concat()).await?;
        self.timeouts
            .until("certificate", 120, async || {
                let ingresses = self.access.objects(&["ingresses", "get", "web", "-n", NS]).await?;
                let status = &ingresses.first().context("no ingress")?["status"];
                ensure!(status["certificateReady"] == true, "{status}");
                Ok(Some(()))
            })
            .await?;
        for node in TOPOLOGY.workers().filter(|n| n.ingress) {
            let ip = self.access.node_ip(&node.name)?;
            let https = format!("-k --resolve web.e2e.test:443:{ip} https://web.e2e.test/");
            self.web_answers(&format!("https on {}", node.name), &https).await?;
            let http = format!("-o /dev/null -w '%{{http_code}}' -H 'Host: web.e2e.test' http://{ip}/");
            let redirect = self.curl(&http).await?;
            ensure!(redirect.out == "308", "http on {}: {}{}", node.name, redirect.out, redirect.err);
        }
        Ok(())
    }

    async fn tcp_ingress(&self) -> Result<()> {
        let route = ["--protocol", "tcp", "--port", "9000", "--service", "web", "--service-port", "80"];
        self.create(&[&["ingresses", "create", "web-tcp", "-n", NS], &route[..]].concat()).await?;
        self.web_answers("tcp ingress", &format!("http://{}:9000/", self.access.node_ip("c1-w1")?)).await
    }

    /// Waits until a test server answers curl.
    async fn web_answers(&self, what: &str, args: &str) -> Result<()> {
        self.timeouts
            .until(what, 60, async || {
                let r = self.curl(args).await?;
                ensure!(from_web(&r), "exit {}: {}{}", r.code, r.out, r.err);
                Ok(Some(()))
            })
            .await
    }

    /// Waits until the path between c1-w2 and c2-w2, which sit behind different
    /// NATs in different clusters, is up and of a kind.
    async fn natted_path(&self, kind: &str) -> Result<()> {
        self.timeouts
            .until(kind, 120, async || {
                let paths = self.access.objects(&["paths", "list"]).await?;
                let path = paths.iter().find(|p| p["meta"]["name"] == "c1-w2--c2-w2").unwrap_or(&Value::Null);
                ensure!(path["type"] == kind && path["up"] == true, "the path is {path}");
                Ok(Some(()))
            })
            .await
    }

    async fn hole_punch(&self) -> Result<()> {
        self.natted_path("PATH_TYPE_WIREGUARD_DIRECT").await?;
        self.reaches("c1-w2", "c2-w2").await
    }

    async fn relay(&self) -> Result<()> {
        self.access.nat("nat-b", NatMode::Symmetric).await?;
        let relayed = async {
            self.natted_path("PATH_TYPE_WIREGUARD_RELAY").await?;
            let traffic = async || self.reaches("c1-w2", "c2-w2").await.map(Some);
            self.timeouts.until("traffic over the relay", 60, traffic).await
        };
        let result = relayed.await;
        self.access.nat("nat-b", NatMode::Cone).await?;
        result
    }
}
