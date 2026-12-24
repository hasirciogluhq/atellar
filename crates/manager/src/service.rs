//! The API the Manager serves to its agents and system workloads.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use atellar_api::v1::{self, NodeState, SubjectType};
use atellar_auth::{Authenticator, Error, NODE_SCOPES, Principal, principal, verify, workload_scopes};
use connectrpc::{ConnectError, InboundStream, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream};

use crate::manager::{Manager, relayed};

/// Accepts the node and workload tokens signed with the cluster key. A node
/// must still exist: deleting it in the Hub revokes it.
#[async_trait]
impl Authenticator for Manager {
    async fn authenticate(&self, credential: &str) -> Result<Principal, Error> {
        let claims = verify(&self.access.cluster_key, credential, SystemTime::now())?;
        if claims.cluster != self.name {
            return Err(Error::Invalid);
        }
        let (ty, scopes) = if claims.ty == SubjectType::Node as i32 {
            if !self.cluster.knows_node(&claims.name).await.map_err(anyhow::Error::from)? {
                return Err(Error::Invalid);
            }
            (SubjectType::Node, Some(NODE_SCOPES))
        } else if claims.ty == SubjectType::Workload as i32 {
            (SubjectType::Workload, workload_scopes(&claims.name))
        } else {
            return Err(Error::Invalid);
        };
        Ok(Principal {
            ty,
            scopes: Some(scopes.ok_or(Error::Invalid)?),
            name: claims.name,
            cluster: claims.cluster,
            key_hash: None,
            expires: Some(UNIX_EPOCH + Duration::from_secs(claims.expires.max(0) as u64)),
        })
    }
}

/// The name of the caller if it is of type `ty`.
fn caller(ctx: &RequestContext, ty: SubjectType, denied: &str) -> Result<String, ConnectError> {
    let caller = principal(ctx).filter(|p| p.ty == ty);
    caller.map(|p| p.name.clone()).ok_or_else(|| ConnectError::permission_denied(denied))
}

/// The service, whose streams share the Manager.
pub struct Service(pub Arc<Manager>);

impl v1::ManagerService for Service {
    /// Joins a node: the Hub checks the join token and issues the node's
    /// identity; the Manager only relays.
    async fn register_node(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, v1::RegisterNodeRequest>,
    ) -> ServiceResult<v1::RegisterNodeResponse> {
        let manager = &self.0;
        manager.check_leader()?;
        let request = request.to_owned_message();
        let joined = manager.hub.register_node(request.clone()).await.map_err(relayed)?.into_owned();
        // The Hub's feed may not have it yet, which must not revoke it.
        manager.live().joined.insert(joined.node.clone());
        let status = v1::NodeStatus {
            state: NodeState::NotReady.into(),
            backbone_ip: joined.backbone_ip.clone(),
            wireguard_public_key: request.wireguard_public_key,
            ..Default::default()
        };
        let node = v1::Node {
            meta: v1::Meta { name: joined.node.clone(), labels: request.labels, ..Default::default() }.into(),
            cluster: joined.cluster.clone(),
            status: status.into(),
            ..Default::default()
        };
        if !manager.cluster.create(node.clone()).await? {
            // It was deleted in the Hub and joined again before that got here.
            let replace = |old: &mut v1::Node| {
                old.meta.get_or_insert_default().labels.clone_from(&node.meta.labels);
                old.status.clone_from(&node.status);
                true
            };
            manager.cluster.mutate("", &joined.node, replace).await?;
        }
        tracing::info!(node = joined.node, "node joined");
        Response::ok(joined)
    }

    async fn renew_node(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::RenewNodeRequest>,
    ) -> ServiceResult<v1::RenewNodeResponse> {
        const DENIED: &str = "a node renews only itself";
        let request = request.to_owned_message();
        if caller(&ctx, SubjectType::Node, DENIED)? != request.node {
            return Err(ConnectError::permission_denied(DENIED));
        }
        Response::ok(self.0.hub.renew_node(request).await.map_err(relayed)?.into_owned())
    }

    async fn sync(
        &self,
        ctx: RequestContext,
        messages: InboundStream<v1::AgentMessage>,
    ) -> ServiceResult<ServiceStream<v1::AgentUpdate>> {
        let node = caller(&ctx, SubjectType::Node, "only nodes sync")?;
        self.0.check_leader()?;
        self.0.clone().sync_agent(node, ctx.peer_addr().map(|a| a.ip().to_canonical()), messages)
    }

    async fn subscribe(
        &self,
        ctx: RequestContext,
        messages: InboundStream<v1::WorkloadMessage>,
    ) -> ServiceResult<ServiceStream<v1::WorkloadUpdate>> {
        let name = caller(&ctx, SubjectType::Workload, "only system workloads subscribe")?;
        self.0.check_leader()?;
        self.0.clone().serve_workload(name, messages).await
    }
}
