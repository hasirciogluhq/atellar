use atellar_api::v1;

use crate::api::{Api, api};

/// Forwarded by Managers and kept for an hour.
impl Api for v1::Event {}

api! { EventService for Event {
    list: list_events -> ListEventsResponse,
    watch: watch_events -> EventEvent,
} }
