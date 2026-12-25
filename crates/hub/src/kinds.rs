//! The API of every kind, one file each.

mod access_grants;
mod api_keys;
mod clusters;
mod configs;
mod containers;
mod cron_jobs;
mod custom_kinds;
mod daemon_sets;
mod deployments;
mod events;
mod ingresses;
mod jobs;
mod join_tokens;
mod namespaces;
mod network_policies;
mod nodes;
mod objects;
mod role_bindings;
mod roles;
mod secrets;
mod services;
mod topology;
mod users;

use atellar_api::v1;
use connectrpc::{ConnectError, Router};

use crate::Hub;

pub(crate) use custom_kinds::fill;
pub(crate) use deployments::take_status;
pub(crate) use namespaces::prefixes;

/// Refuses a change of something the Hub itself maintains.
fn system_object() -> ConnectError {
    ConnectError::failed_precondition("system objects cannot be changed")
}

/// Every service the Hub serves.
pub(crate) fn router(hub: std::sync::Arc<Hub>) -> Router {
    macro_rules! register {
        ($router:expr, $($ext:ident),* $(,)?) => {{
            let mut router = $router;
            $(router = v1::$ext::register(hub.clone(), router);)*
            router
        }};
    }
    register!(
        Router::new(),
        AccessGrantServiceExt,
        ApiKeyServiceExt,
        AuditServiceExt,
        ClusterServiceExt,
        ConfigServiceExt,
        ContainerServiceExt,
        CronJobServiceExt,
        DaemonSetServiceExt,
        DeploymentServiceExt,
        EventServiceExt,
        FlowServiceExt,
        HubServiceExt,
        IngressServiceExt,
        JobServiceExt,
        JoinTokenServiceExt,
        KindServiceExt,
        NamespaceServiceExt,
        NetworkPolicyServiceExt,
        NodeServiceExt,
        ObjectServiceExt,
        PathServiceExt,
        RoleBindingServiceExt,
        RoleServiceExt,
        SecretServiceExt,
        SegmentServiceExt,
        ServiceServiceExt,
        UserServiceExt,
    )
}
