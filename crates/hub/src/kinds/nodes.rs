use atellar_api::v1;
use connectrpc::ConnectError;

use crate::Hub;
use crate::api::{Api, api};

/// Nodes are created by joining. An update only changes labels, annotations
/// and unschedulable; the node's Manager reports the rest.
impl Api for v1::Node {
    async fn update(&mut self, old: &Self, _: &Hub) -> Result<(), ConnectError> {
        self.cluster.clone_from(&old.cluster);
        self.status.clone_from(&old.status);
        Ok(())
    }

    /// Deleting a node revokes it: its Manager drops it from the cluster and
    /// rejects its token once the node is gone from the Hub's list.
    async fn remove(&self, hub: &Hub) -> Result<(), ConnectError> {
        hub.revoke_keys(v1::SubjectType::Node, &self.meta.name).await
    }
}

api! { NodeService for Node {
    list: list_nodes -> ListNodesResponse,
    get: get_node,
    watch: watch_nodes -> NodeEvent,
    update: update_node,
    delete: delete_node,
} }
