use std::collections::HashMap;

use atellar_api::v1::{self, NodeState};
use atellar_store::{ListOptions, matches};
use connectrpc::ConnectError;

use crate::Hub;

/// The connected cluster with the most free CPU that matches the selector; the
/// first by name of equals. A disconnected Manager could not start anything.
fn pick_cluster<'a>(
    clusters: impl IntoIterator<Item = &'a v1::Cluster>,
    free: &HashMap<&str, i64>,
    selector: &buffa::Map<String, String>,
) -> Option<&'a str> {
    let mut best = None;
    for cluster in clusters {
        if !cluster.status.connected || !matches(selector, &cluster.meta.labels) {
            continue;
        }
        let name = cluster.meta.name.as_str();
        let free = free.get(name).copied().unwrap_or(0);
        if best.is_none_or(|(_, most)| free > most) {
            best = Some((name, free));
        }
    }
    best.map(|(name, _)| name)
}

impl Hub {
    /// Picks the cluster of a new workload that runs in one cluster. With public
    /// ports, one with a node for them is preferred.
    pub(crate) async fn place(
        &self,
        placement: &v1::Placement,
        spec: &v1::ContainerSpec,
    ) -> Result<String, ConnectError> {
        let public = !spec.public_ports.is_empty();
        let clusters = self.table::<v1::Cluster>().list(&ListOptions::default()).await?;
        let nodes = self.table::<v1::Node>().list(&ListOptions::default()).await?;
        // CPU millis over the Ready nodes of each cluster.
        let mut free = HashMap::new();
        let schedulable = nodes.iter().filter(|n| n.status.state == NodeState::Ready && !n.unschedulable);
        for node in schedulable.filter(|n| !public || n.is_public()) {
            let millis = node.status.capacity.cpu_millis - node.status.allocated.cpu_millis;
            *free.entry(node.cluster.as_str()).or_default() += millis;
        }
        let clusters = || clusters.iter().map(|c| &**c);
        let with_public_nodes = clusters().filter(|c| public && free.contains_key(c.meta.name.as_str()));
        pick_cluster(with_public_nodes, &free, &placement.cluster_selector)
            .or_else(|| pick_cluster(clusters(), &free, &placement.cluster_selector))
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                ConnectError::failed_precondition("placement: no connected cluster matches the cluster selector")
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_most_free_connected_match() {
        let labels =
            |region: &str| [("region".to_owned(), region.to_owned())].into_iter().collect::<buffa::Map<_, _>>();
        let clusters: Vec<_> =
            [("a", true, "eu"), ("b", true, "eu"), ("c", false, "eu"), ("d", true, "us"), ("e", true, "sa")]
                .map(|(name, connected, region)| v1::Cluster {
                    meta: v1::Meta { name: name.into(), labels: labels(region), ..Default::default() }.into(),
                    status: v1::ClusterStatus { connected, ..Default::default() }.into(),
                    ..Default::default()
                })
                .into();
        let free = HashMap::from([("a", 1000), ("b", 3000), ("c", 9000), ("d", 5000), ("e", -500)]);
        for (name, selector, want) in [
            ("most free in region", labels("eu"), Some("b")),
            ("no selector", Default::default(), Some("d")),
            ("no match", labels("ap"), None),
            ("overcommitted", labels("sa"), Some("e")),
        ] {
            assert_eq!(pick_cluster(&clusters, &free, &selector), want, "{name}");
        }
        assert_eq!(pick_cluster(&clusters[..2], &HashMap::new(), &labels("eu")), Some("a"), "the first of equals");
    }
}
