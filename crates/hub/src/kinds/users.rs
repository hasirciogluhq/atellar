use atellar_api::v1;
use atellar_store::Kind;
use connectrpc::ConnectError;

use crate::Hub;
use crate::api::{Api, api};

impl Api for v1::User {
    async fn remove(&self, hub: &Hub) -> Result<(), ConnectError> {
        hub.revoke_keys(v1::SubjectType::User, &self.meta.name).await?;
        // A later user of that name must not get them.
        hub.delete_of_subject(Kind::RoleBindings, v1::SubjectType::User, &self.meta.name).await
    }
}

api! { UserService for User {
    list: list_users -> ListUsersResponse,
    get: get_user,
    watch: watch_users -> UserEvent,
    create: create_user(CreateUserRequest.user),
    update: update_user,
    delete: delete_user,
} }
