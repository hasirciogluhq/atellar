use atellar_api::v1;

use crate::api::{Api, api};

impl Api for v1::Config {}

api! { ConfigService for Config {
    list: list_configs -> ListConfigsResponse,
    get: get_config,
    watch: watch_configs -> ConfigEvent,
    create: create_config(CreateConfigRequest.config),
    update: update_config,
    delete: delete_config,
} }
