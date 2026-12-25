use atellar_api::v1::{self, SubjectType};
use atellar_store::Kind;
use connectrpc::ConnectError;

use crate::Hub;
use crate::access::Access;
use crate::api::{Api, api};

impl Api for v1::RoleBinding {
    async fn prepare(&mut self, hub: &Hub) -> Result<(), ConnectError> {
        if self.subject_type != SubjectType::User && self.subject_type != SubjectType::Automation {
            return Err(ConnectError::invalid_argument("role bindings are for users and automations"));
        }
        if self.subject.is_empty() {
            return Err(ConnectError::invalid_argument("subject is required"));
        }
        hub.store.get(Kind::Roles, "", &self.role).await?;
        if !self.scope_namespace.is_empty() {
            hub.store.get(Kind::Namespaces, "", &self.scope_namespace).await?;
        }
        Ok(())
    }

    async fn update(&mut self, _: &Self, hub: &Hub) -> Result<(), ConnectError> {
        self.prepare(hub).await
    }

    /// Nobody can give more than they have, also not to themselves.
    async fn authorize(&self, _: Option<&Self>, access: &Access, hub: &Hub) -> Result<(), ConnectError> {
        hub.check_role(access, &self.scope_namespace, &self.role).await
    }
}

api! { RoleBindingService for RoleBinding {
    list: list_role_bindings -> ListRoleBindingsResponse,
    get: get_role_binding,
    watch: watch_role_bindings -> RoleBindingEvent,
    create: create_role_binding(CreateRoleBindingRequest.role_binding),
    update: update_role_binding,
    delete: delete_role_binding,
} }
