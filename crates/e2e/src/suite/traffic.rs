//! How traffic between containers fares: while something changes, and how much
//! of it fits through.

use std::collections::BTreeSet;

use anyhow::{Context, Result, ensure};
use futures::future::try_join_all;
use tokio::time::Instant;

use super::{NS, OTHER, Suite, web};
use crate::deploy::Access;
use crate::process::{Timeouts, quote};

/// One pair of workers for each kind of path between nodes.
const PATHS: [(&str, &str, &str); 3] =
    [("same segment", "c1-w1", "c3-w1"), ("public addresses", "c1-w1", "c2-w1"), ("hole punched", "c1-w2", "c2-w2")];
/// The longest pause of traffic while something is upgraded.
const PAUSE: u64 = 5;
/// How long a resolver waits for both nameservers, one after the other. The DNS
/// container of a node is replaced when the Hub's version changes, and nobody
/// answers meanwhile.
const RESOLVER: u64 = 2 * 5;

/// Sets up what is measured. Only these paths have to work: the old version of
/// an upgrade may not bring up all others.
async fn with_traffic<A: Access>(access: &A, timeouts: Timeouts) -> Result<Suite<'_, A>> {
    let suite = Suite::new(access, timeouts).await?;
    for (what, from, to) in PATHS {
        timeouts.until(what, 120, async || suite.reaches(from, to).await.map(Some)).await?;
    }
    suite.service_balances().await?;
    Ok(suite)
}

/// Fails unless the containers go on and traffic pauses for a moment at most
/// while `change` runs.
pub async fn undisturbed(
    access: &impl Access,
    timeouts: Timeouts,
    change: impl AsyncFnOnce() -> Result<()>,
) -> Result<()> {
    let suite = with_traffic(access, timeouts).await?;
    let users = |tasks: BTreeSet<String>| tasks.into_iter().filter(|t| !t.starts_with("atellar-system_"));
    let before: Vec<_> = suite.all_tasks().await?.into_iter().flat_map(users).collect();
    let to = |node: &str| format!("http://{}:8080/", suite.ips[node]);
    let services = access.objects(&["services", "get", "web", "-n", NS]).await?;
    let service = services.first().and_then(|s| s["status"]["ipv4"].as_str()).context("the Service has no address")?;
    let mut probes: Vec<_> = PATHS.iter().map(|(what, a, b)| (*what, *a, to(b), PAUSE)).collect();
    probes.push(("a Service", "c3-w2", format!("http://{service}/"), PAUSE));
    probes.push(("a Service by name", "c3-w1", "http://web/".to_owned(), RESOLVER + PAUSE));
    // Each successful request leaves its time in a file.
    try_join_all(probes.iter().map(async |(what, node, url, _)| {
        let ask = format!("wget -qO /dev/null -T 1 {url} && cat /proc/uptime || sleep 0.1");
        let ask = format!("rm -f /stop; until [ -e /stop ]; do {ask}; done >'/{what}'");
        let r = suite.in_web(NS, node, "-d", &format!("sh -c {}", quote(&ask))).await?;
        ensure!(r.ok(), "{}", r.err);
        Ok(())
    }))
    .await?;

    let changed = change().await;
    let longest = "NR > 1 && $1 - last > max { max = $1 - last } { last = $1 } END { print NR, max + 0 }";
    let mut pauses = Vec::new();
    for (what, node, _, limit) in &probes {
        let read = format!("touch /stop; awk {} '/{what}'", quote(longest));
        let r = suite.in_web(NS, node, "", &format!("sh -c {}", quote(&read))).await?;
        println!("      {what}: requests and longest pause in seconds: {}", r.out);
        let pause = r.out.split_once(' ').and_then(|(_, max)| max.parse::<f64>().ok());
        pauses.push((what, pause, suite.seconds(*limit) as f64));
    }
    changed?;
    let after: BTreeSet<_> = suite.all_tasks().await?.into_iter().flat_map(users).collect();
    let gone: Vec<_> = before.iter().filter(|t| !after.contains(*t)).collect();
    ensure!(gone.is_empty(), "these containers did not go on: {gone:?}");
    let short = pauses.iter().all(|(_, pause, limit)| pause.is_some_and(|p| p < *limit));
    ensure!(short, "a pause is over its limit: {pauses:?}");
    suite.every_path().await
}

/// Prints how fast containers reach each other.
pub async fn load(access: &impl Access, timeouts: Timeouts) -> Result<()> {
    const MIB: u32 = 1024;
    const REQUESTS: u32 = 300;
    let suite = with_traffic(access, timeouts).await?;
    let run = async |namespace: &str, node: &str, script: &str| {
        let r = suite.in_web(namespace, node, "", &format!("sh -c {}", quote(script))).await?;
        ensure!(r.ok(), "{node}: {script}: {}{}", r.out, r.err);
        anyhow::Ok(())
    };
    let same = ("same node", "c1-w1", "c1-w1");
    for (what, from, to) in [same].into_iter().chain(PATHS) {
        // Another container, also on the same node.
        let (namespace, ip) = match from == to {
            true => (OTHER, suite.running(OTHER, &web(to), 60).await?),
            false => (NS, suite.ips[to].clone()),
        };
        run(namespace, to, &format!("truncate -s {MIB}M /www/big")).await?;
        let start = Instant::now();
        run(NS, from, &format!("wget -qO /dev/null http://{ip}:8080/big")).await?;
        let gbit = f64::from(MIB) * 8.0 * 1.048_576 / 1000.0 / start.elapsed().as_secs_f64();
        run(namespace, to, "rm /www/big").await?;
        println!("{what}: {gbit:.2} Gbit/s");
    }
    let start = Instant::now();
    run(NS, "c3-w2", &format!("for i in $(seq {REQUESTS}); do wget -qO /dev/null http://web/ || exit 1; done")).await?;
    println!(
        "requests to a Service by name, one after another: {:.0}/s",
        f64::from(REQUESTS) / start.elapsed().as_secs_f64()
    );
    Ok(())
}
