use atellar_api::v1;
use atellar_auth::valid_scope;
use connectrpc::ConnectError;

use super::system_object;
use crate::Hub;
use crate::access::Access;
use crate::api::{Api, api};

impl Api for v1::Role {
    async fn prepare(&mut self, _: &Hub) -> Result<(), ConnectError> {
        self.builtin = false;
        validate(self)
    }

    async fn update(&mut self, old: &Self, _: &Hub) -> Result<(), ConnectError> {
        changeable(old)?;
        self.builtin = false;
        validate(self)
    }

    /// Nobody can give more than they have, also not to themselves.
    async fn authorize(&self, _: Option<&Self>, access: &Access, _: &Hub) -> Result<(), ConnectError> {
        access.check_covers(self, "")
    }

    async fn remove(&self, _: &Hub) -> Result<(), ConnectError> {
        changeable(self)
    }
}

fn changeable(role: &v1::Role) -> Result<(), ConnectError> {
    if role.builtin { Err(system_object()) } else { Ok(()) }
}

fn validate(role: &v1::Role) -> Result<(), ConnectError> {
    match role.scopes.iter().find(|s| !valid_scope(s)) {
        None => Ok(()),
        Some(scope) => Err(ConnectError::invalid_argument(format!("unknown scope {scope:?}"))),
    }
}

api! { RoleService for Role {
    list: list_roles -> ListRolesResponse,
    get: get_role,
    watch: watch_roles -> RoleEvent,
    create: create_role(CreateRoleRequest.role),
    update: update_role,
    delete: delete_role,
} }
