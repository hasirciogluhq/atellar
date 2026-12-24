use atellar_api::v1;
use connectrpc::ConnectError;

use crate::Hub;
use crate::api::{Api, api};

/// Written by Managers; operators only change the trust flag, which Managers
/// receive through their feed.
impl Api for v1::Segment {
    async fn update(&mut self, old: &Self, _: &Hub) -> Result<(), ConnectError> {
        *self = Self { trusted: self.trusted, ..old.clone() };
        Ok(())
    }
}

/// Written by Managers; operators only change the override.
impl Api for v1::Path {
    async fn update(&mut self, old: &Self, _: &Hub) -> Result<(), ConnectError> {
        *self = Self { r#override: self.r#override.take().into(), ..old.clone() };
        Ok(())
    }
}

api! { SegmentService for Segment {
    list: list_segments -> ListSegmentsResponse,
    get: get_segment,
    watch: watch_segments -> SegmentEvent,
    update: update_segment,
} }

api! { PathService for Path {
    list: list_paths -> ListPathsResponse,
    get: get_path,
    watch: watch_paths -> PathEvent,
    update: update_path,
} }
