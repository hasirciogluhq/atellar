//! Admits Managers and nodes and gives them their credentials and addresses.

use std::time::SystemTime;

use atellar_api::v1::{self, JoinTokenKind, NetworkType, NodeState, SubjectType};
use atellar_ipam::{BLOCK_BITS_4, BLOCK_BITS_6, next_block};
use atellar_pki::{Identity, Kind, parse_csr};
use atellar_store::{Error, ListOptions};
use connectrpc::ConnectError;
use ipnet::IpNet;

use crate::Hub;
use crate::api::valid_name;
use crate::kinds::prefixes;

type Result<T, E = ConnectError> = std::result::Result<T, E>;

impl Hub {
    pub(crate) async fn admit_manager(&self, req: v1::RegisterManagerRequest) -> Result<v1::RegisterManagerResponse> {
        let token = self.consume_token(&req.token, JoinTokenKind::Manager).await?;
        let cluster = token.cluster.clone();
        let meta = v1::Meta { name: cluster.clone(), ..Default::default() }.into();
        self.create_missing(v1::Cluster { meta, ..Default::default() }).await?;
        let cluster_key = self.cluster_key(&cluster).await?;
        let cert_pem = self.sign_csr(&req.csr_pem, &Identity::new(Kind::Manager, &cluster, "manager"))?;
        let api_key = self.issue_key(SubjectType::Manager, &cluster, Default::default()).await?.secret;
        tracing::info!(cluster, "manager registered");
        let ca_pem = self.ca_pem().to_owned();
        Ok(v1::RegisterManagerResponse { cluster, api_key, ca_pem, cert_pem, cluster_key, ..Default::default() })
    }

    pub(crate) async fn admit_node(
        &self,
        cluster: String,
        req: v1::RegisterNodeRequest,
    ) -> Result<v1::RegisterNodeResponse> {
        let name = req.name;
        valid_name(&name).map_err(ConnectError::invalid_argument)?;
        if self.table::<v1::Node>().find("", &name).await?.is_some() {
            return Err(ConnectError::already_exists(format!(
                "node {name:?} already exists; delete it before joining again"
            )));
        }
        let token = self.consume_token(&req.token, JoinTokenKind::Node).await?;
        if token.cluster != cluster {
            let message = format!("token is for cluster {:?}, not {cluster:?}", token.cluster);
            return Err(ConnectError::permission_denied(message));
        }
        let backbone_ip = self.next_ip("backbone", self.config.backbone_pool.into()).await?.to_string();
        let node = v1::Node {
            meta: v1::Meta { name: name.clone(), labels: req.labels, ..Default::default() }.into(),
            cluster: cluster.clone(),
            status: v1::NodeStatus {
                state: NodeState::NotReady.into(),
                backbone_ip: backbone_ip.clone(),
                wireguard_public_key: req.wireguard_public_key,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };
        self.table().create(node, "").await?;
        let credentials = self.node_credentials(&cluster, &name, &backbone_ip, &req.csr_pem).await?;
        tracing::info!(cluster, node = name, backbone = backbone_ip, "node registered");
        Ok(v1::RegisterNodeResponse {
            node: name,
            cluster,
            api_key: credentials.api_key,
            backbone_ip,
            cert_pem: credentials.cert_pem,
            ca_pem: self.ca_pem().to_owned(),
            ..Default::default()
        })
    }

    pub(crate) async fn renew_node_credentials(
        &self,
        cluster: &str,
        req: v1::RenewNodeRequest,
    ) -> Result<v1::RenewNodeResponse> {
        let node = self.table::<v1::Node>().get("", &req.node).await?;
        if node.cluster != cluster {
            return Err(ConnectError::permission_denied("node belongs to another cluster"));
        }
        self.node_credentials(cluster, &req.node, &node.status.backbone_ip, &req.csr_pem).await
    }

    /// Signs a node token with the cluster key, stores its hash for listing and
    /// revocation, and signs the node's certificate.
    async fn node_credentials(
        &self,
        cluster: &str,
        node: &str,
        backbone_ip: &str,
        csr_pem: &str,
    ) -> Result<v1::RenewNodeResponse> {
        let key = self.cluster_key(cluster).await?;
        let cert_pem = self.sign_csr(csr_pem, &Identity::new(Kind::Node, cluster, node).with_sans([backbone_ip]))?;
        let api_key = atellar_auth::sign(&key, SubjectType::Node, node, cluster, SystemTime::now());
        self.store_key(SubjectType::Node, node, &api_key, Default::default()).await?;
        Ok(v1::RenewNodeResponse { api_key, cert_pem, ..Default::default() })
    }

    pub(crate) fn sign_csr(&self, csr_pem: &str, identity: &Identity) -> Result<String> {
        let key = parse_csr(csr_pem).map_err(|e| ConnectError::invalid_argument(format!("csr: {e:#}")))?;
        self.ca.sign(&key, identity, SystemTime::now()).map_err(|e| ConnectError::internal(format!("{e:#}")))
    }

    /// Hands a cluster a new block for a namespace: from the global pool for
    /// Default namespaces, from the namespace's CIDR for Private ones. Blocks
    /// are named by their CIDR, so Hubs cannot hand out the same one twice.
    pub(crate) async fn new_block(&self, cluster: &str, req: v1::AllocateBlockRequest) -> Result<v1::IPBlock> {
        let id = req.namespace_id;
        let by_id = ListOptions::field("namespace_id", id.to_string());
        let namespaces = self.table::<v1::Namespace>().list(&by_id).await?;
        let namespace = namespaces.first().ok_or_else(|| ConnectError::not_found(format!("namespace {id}")))?;
        let private = namespace.network_type == NetworkType::Private;
        let (v4, v6) = if private {
            prefixes(&namespace.cidrs)
        } else {
            (Some(self.config.default_pool_v4.into()), Some(self.config.default_pool_v6.into()))
        };
        let (pool, bits): (Option<IpNet>, _) = match req.family {
            4 => (v4, BLOCK_BITS_4),
            6 => (v6, BLOCK_BITS_6),
            _ => return Err(ConnectError::invalid_argument("family must be 4 or 6")),
        };
        let pool = pool.ok_or_else(|| ConnectError::internal(format!("namespace {id} has no CIDRs")))?;
        let bits = bits.max(pool.prefix_len());
        loop {
            let blocks = self.table::<v1::IPBlock>().list(&ListOptions::default()).await?;
            // Private namespaces may overlap others; only their own blocks count.
            let used: Vec<IpNet> = blocks
                .iter()
                .filter(|b| !private || b.namespace_id == id)
                .filter_map(|b| b.cidr.parse().ok())
                .collect();
            let cidr = next_block(pool, bits, &used)
                .map_err(|e| ConnectError::resource_exhausted(format!("namespace {}: {e}", namespace.meta.name)))?;
            let name = if private { format!("{id}-{cidr}") } else { cidr.to_string() };
            let block = v1::IPBlock {
                meta: v1::Meta { name, ..Default::default() }.into(),
                cluster: cluster.to_owned(),
                namespace_id: id,
                cidr: cidr.to_string(),
                ..Default::default()
            };
            match self.table().create(block, "").await {
                Err(Error::Exists) => {}
                created => return Ok((*created?).clone()),
            }
        }
    }
}
