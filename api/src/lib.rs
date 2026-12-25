//! The `atellar.v1` API, generated from `atellar/v1/*.proto` at build time.

mod ingress;
mod public;

mod generated {
    #![allow(clippy::all)]
    connectrpc::include_generated!();
}

use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use buffa::{EnumValue, Enumeration, Message, MessageField};
pub use buffa_types::google::protobuf::Timestamp;
pub use generated::atellar::v1;
pub use generated::atellar::v1::__buffa::oneof::resource::Kind as ResourceKind;

/// The routing domain shared by all Default namespaces.
pub const DEFAULT_DOMAIN: u32 = 1;

/// The routing domain of a namespace: [`DEFAULT_DOMAIN`] for every Default
/// namespace, the namespace ID for a Private one (never equal to
/// [`DEFAULT_DOMAIN`], which is the system namespace's own ID).
pub fn domain_id(ns: &v1::Namespace) -> u32 {
    if ns.network_type == v1::NetworkType::Private { ns.namespace_id } else { DEFAULT_DOMAIN }
}

/// The short lowercase name of an enum value, as stored in table columns and
/// printed by the CLI: `CONTAINER_PHASE_RUNNING` is `running`. A value from a
/// newer schema is its number.
pub fn enum_name<E: Enumeration>(e: EnumValue<E>) -> String {
    match e {
        EnumValue::Known(e) => {
            let zero = E::from_i32(0).map_or("", |z| z.proto_name());
            let prefix = zero.strip_suffix("UNSPECIFIED").unwrap_or("");
            let name = e.proto_name();
            name.strip_prefix(prefix).unwrap_or(name).to_lowercase()
        }
        EnumValue::Unknown(n) => n.to_string(),
    }
}

/// Wraps a message into the [`v1::Resource`] a sync stream carries.
pub fn resource(kind: impl Into<ResourceKind>) -> v1::Resource {
    v1::Resource { kind: Some(kind.into()), ..Default::default() }
}

pub fn timestamp(t: SystemTime) -> Timestamp {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    Timestamp { seconds: d.as_secs() as i64, nanos: d.subsec_nanos() as i32, ..Default::default() }
}

/// The time of a timestamp; one before 1970 is the epoch.
pub fn system_time(t: &Timestamp) -> SystemTime {
    UNIX_EPOCH + Duration::new(t.seconds.max(0) as u64, t.nanos.clamp(0, 999_999_999) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_names() {
        assert_eq!(enum_name::<v1::ContainerPhase>(v1::ContainerPhase::Running.into()), "running");
        assert_eq!(enum_name::<v1::EventType>(v1::EventType::Unspecified.into()), "unspecified");
        assert_eq!(enum_name::<v1::EventType>(EnumValue::Unknown(99)), "99");
    }

    #[test]
    fn timestamps_round_trip() {
        let t = UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789);
        assert_eq!(system_time(&timestamp(t)), t);
    }
}
