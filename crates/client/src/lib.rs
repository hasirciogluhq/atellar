//! Client of the Hub API for the CLI, tests and tools: the generated clients of
//! every public service, set up with the Hub's pinned CA and an API key.

use anyhow::Result;
use atellar_api::v1;
use atellar_auth::{Bearer, Credential};
use atellar_pki::Transport;

macro_rules! services {
    ($($field:ident: $client:ident),* $(,)?) => {
        /// Calls one Hub. Clones share the connection and the API key.
        #[derive(Clone)]
        pub struct Client {
            /// The API key every call sends; a renewed one can replace it.
            pub credential: Credential,
            $(pub $field: v1::$client<Bearer<Transport>>),*
        }

        impl Client {
            /// A client of the Hub at `addr` (`host:port`) that trusts only
            /// `ca_pem` and authenticates with `api_key`. It connects on the
            /// first call.
            pub fn new(addr: &str, api_key: &str, ca_pem: &str) -> Result<Self> {
                let (transport, config) = atellar_pki::connect(ca_pem, addr, None)?;
                let credential = Credential::new(api_key);
                let transport = Bearer::new(transport, credential.clone());
                Ok(Self { credential, $($field: v1::$client::new(transport.clone(), config.clone())),* })
            }
        }
    };
}

services! {
    access_grants: AccessGrantServiceClient,
    api_keys: ApiKeyServiceClient,
    audit: AuditServiceClient,
    clusters: ClusterServiceClient,
    configs: ConfigServiceClient,
    containers: ContainerServiceClient,
    cron_jobs: CronJobServiceClient,
    daemon_sets: DaemonSetServiceClient,
    deployments: DeploymentServiceClient,
    events: EventServiceClient,
    flows: FlowServiceClient,
    ingresses: IngressServiceClient,
    jobs: JobServiceClient,
    join_tokens: JoinTokenServiceClient,
    kinds: KindServiceClient,
    namespaces: NamespaceServiceClient,
    network_policies: NetworkPolicyServiceClient,
    nodes: NodeServiceClient,
    objects: ObjectServiceClient,
    paths: PathServiceClient,
    role_bindings: RoleBindingServiceClient,
    roles: RoleServiceClient,
    secrets: SecretServiceClient,
    segments: SegmentServiceClient,
    services: ServiceServiceClient,
    users: UserServiceClient,
}
