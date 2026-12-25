use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use atellar_backbone::PrivateKey;
use atellar_pki::{Issued, KeyPair};
use atellar_runtime::{Client, Event};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::container::{Dirs, Node};
use crate::credentials::Credentials;
use crate::leftovers;
use crate::manager::Manager;
use crate::network::NodeNetwork;
use crate::reconcile::Reconciler;
use crate::{flows, node};

/// Messages to the Manager waiting for the stream; more are dropped.
const MESSAGE_QUEUE: usize = 256;
const RETRY_AFTER: Duration = Duration::from_secs(5);

/// How the agent runs on the node.
pub struct Config {
    /// The credentials file of `atellar agent join`.
    pub credentials: PathBuf,
    /// The containerd socket.
    pub containerd: PathBuf,
    /// The cluster's DNS domain, the containers' search path.
    pub dns_domain: String,
}

/// Runs the node until `shutdown`; containers and their traffic go on after it.
pub async fn run(config: Config, shutdown: CancellationToken) -> Result<()> {
    let credentials = Credentials::load(&config.credentials)?;
    let Credentials { cluster, node: name, ca_pem, .. } = credentials.clone();
    let issued = Issued { cert_pem: credentials.cert_pem.clone(), key_pem: credentials.key_pem.clone() };
    let key_pair = KeyPair::new(&issued, &ca_pem)?;
    let backbone_ip = credentials.backbone_ip.parse().context("backbone IP")?;
    let wireguard_key: PrivateKey = credentials.wireguard_key.parse().context("WireGuard key")?;
    let dirs = Dirs {
        log: "/var/log/atellar/containers".into(),
        run: "/run/atellar".into(),
        state: "/var/lib/atellar".into(),
    };

    let client = Client::open(&config.containerd).await;
    let client = Arc::new(client.with_context(|| format!("containerd at {}", config.containerd.display()))?);
    let pin_dir = atellar_datapath::PIN_DIR.as_ref();
    let network = NodeNetwork::open(pin_dir, &dirs.state, backbone_ip, &wireguard_key).await?;
    let network = Arc::new(network);
    let (messages, queued) = mpsc::channel(MESSAGE_QUEUE);
    let manager = Arc::new(Manager::new(credentials, config.credentials, dirs.log.clone(), key_pair.clone(), queued));
    let node = Arc::new(Node {
        name: name.clone(),
        dirs,
        dns_domain: config.dns_domain,
        runtime: client.clone(),
        network: network.clone(),
        state: manager.state.clone(),
        messages: messages.clone(),
        data: watch::Sender::default(),
        images: watch::Sender::default(),
    });
    let mut reconciler = Reconciler::new(node.clone(), manager.clone());
    reconciler.restore().await?;

    let mut tasks = JoinSet::<Result<()>>::new();
    let (runtime, containers) = (client.clone(), reconciler.containers.clone());
    let on_event = move |event| match event {
        Event::Exit(exit) => containers.exit(exit),
        Event::Image => node.images.send_replace(()),
    };
    tasks.spawn(async move { runtime.watch(on_event).await });
    let (keeper, node) = (manager.clone(), reconciler.node.clone());
    tasks.spawn(async move { keeper.keep_lease(&node).await });
    let (runtime, node) = (client.clone(), reconciler.node.clone());
    tasks.spawn(async move { leftovers::collect(&node.dirs, &runtime).await });
    let (state, node) = (manager.state.clone(), name.clone());
    tasks.spawn(async move { node::heartbeat(&state, &node, wireguard_key.public_key()).await });
    let origin = network.clone();
    tasks.spawn(async move { origin.serve_origin(&key_pair, &ca_pem).await });
    tasks.spawn(async move {
        loop {
            let Err(e) = flows::export(&network, &cluster, &name, &messages).await;
            tracing::warn!("flow records: {e:#}");
            sleep(RETRY_AFTER).await;
        }
    });
    let renewer = manager.clone();
    tasks.spawn(async move { renewer.keep_credentials().await });
    // Last: its first snapshot holds every container taken over.
    tasks.spawn(async move { manager.follow().await });
    tracing::info!("agent started");

    // None of the tasks ends by itself; if one does, a new process is better than
    // a node that lacks it.
    let result = tokio::select! {
        () = reconciler.run(shutdown) => Ok(()),
        Some(ended) = tasks.join_next() => ended.context("agent task").and_then(|r| r).and_then(|()| bail!("a task of the agent ended")),
    };
    tasks.shutdown().await;
    if let Some(client) = Arc::into_inner(client) {
        client.close().await;
    }
    result
}
