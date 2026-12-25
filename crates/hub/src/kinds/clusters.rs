use atellar_api::{MessageField, enum_name, v1};
use atellar_auth::new_secret;
use atellar_store::{Kind, ListOptions};
use connectrpc::ConnectError;

use crate::api::{Api, api};
use crate::{Hub, claim};

/// A node stops its containers 20 s before they are replaced and needs up to
/// 15 s to find out that its Manager is down and not only cut off.
const MIN_NODE_LOST_SECONDS: i32 = 40;

fn validate(cluster: &v1::Cluster) -> Result<(), ConnectError> {
    if cluster.node_lost_seconds == 0 || cluster.node_lost_seconds >= MIN_NODE_LOST_SECONDS {
        return Ok(());
    }
    Err(ConnectError::invalid_argument(format!("node_lost_seconds must be at least {MIN_NODE_LOST_SECONDS}")))
}

impl Api for v1::Cluster {
    async fn prepare(&mut self, hub: &Hub) -> Result<(), ConnectError> {
        validate(self)?;
        self.status = MessageField::none();
        hub.cluster_key(&self.meta.name).await?;
        Ok(())
    }

    async fn update(&mut self, old: &Self, _: &Hub) -> Result<(), ConnectError> {
        self.status.clone_from(&old.status);
        validate(self)
    }

    async fn remove(&self, hub: &Hub) -> Result<(), ConnectError> {
        let name = &self.meta.name;
        let nodes = hub.store.list(Kind::Nodes, &ListOptions::field("cluster", name)).await?.len();
        if nodes > 0 {
            return Err(ConnectError::failed_precondition(format!("cluster still has {nodes} nodes")));
        }
        hub.revoke_keys(v1::SubjectType::Manager, name).await?;
        hub.forget_daemon_set_status(|key| key.rsplit('/').next() == Some(name)).await?;
        Ok(())
    }
}

impl Hub {
    /// The key that signs a cluster's node and workload tokens, created on
    /// first use.
    pub(crate) async fn cluster_key(&self, cluster: &str) -> Result<Vec<u8>, ConnectError> {
        let name = format!("clusterkey/{cluster}");
        loop {
            if let Some(sealed) = self.store.list_keys(&name).await?.get(&name) {
                return self.crypt.open(sealed).map_err(|e| ConnectError::internal(format!("cluster key: {e:#}")));
            }
            if claim(&*self.store, &name).await? {
                let key = new_secret().into_bytes();
                self.store.set_key(&name, &self.crypt.seal(&key), None).await?;
                return Ok(key);
            }
        }
    }

    /// Deletes every API key of a subject.
    pub(crate) async fn revoke_keys(&self, ty: v1::SubjectType, subject: &str) -> Result<(), ConnectError> {
        self.delete_of_subject(Kind::ApiKeys, ty, subject).await
    }

    /// Deletes the API keys or role bindings of a subject.
    pub(crate) async fn delete_of_subject(
        &self,
        kind: Kind,
        ty: v1::SubjectType,
        subject: &str,
    ) -> Result<(), ConnectError> {
        let of_subject = ListOptions::field("subject_type", enum_name(ty.into())).and_field("subject", subject);
        for object in self.store.list(kind, &of_subject).await? {
            self.discard(kind, "", &object.meta().name).await?;
        }
        Ok(())
    }
}

api! { ClusterService for Cluster {
    list: list_clusters -> ListClustersResponse,
    get: get_cluster,
    watch: watch_clusters -> ClusterEvent,
    create: create_cluster(CreateClusterRequest.cluster),
    update: update_cluster,
    delete: delete_cluster,
} }
