use std::collections::HashSet;

use atellar_api::v1::{self, FieldType};
use atellar_auth::Verb;
use atellar_store::{Kind, ListOptions};
use connectrpc::ConnectError;

use crate::Hub;
use crate::access::Access;
use crate::api::{Api, api};
use crate::template::{Template, spec, table};

impl Api for v1::CustomKind {
    async fn prepare(&mut self, _: &Hub) -> Result<(), ConnectError> {
        validate(self).map_err(ConnectError::invalid_argument)
    }

    async fn update(&mut self, _: &Self, hub: &Hub) -> Result<(), ConnectError> {
        self.prepare(hub).await
    }

    /// The Hub creates what the template says in any namespace, so its author
    /// needs the right to do all of that.
    async fn authorize(&self, _: Option<&Self>, access: &Access, hub: &Hub) -> Result<(), ConnectError> {
        for resource in Template::parse(&self.template).and_then(|t| t.sample(self)).unwrap_or_default() {
            access.check(table(&resource), Verb::Write, "")?;
            if let Some(spec) = spec(&resource) {
                hub.check_role(access, "", &spec.role).await?;
            }
        }
        Ok(())
    }

    async fn remove(&self, hub: &Hub) -> Result<(), ConnectError> {
        let name = &self.meta.name;
        match hub.store.list(Kind::Objects, &ListOptions::field("kind", name)).await?.len() {
            0 => Ok(()),
            n => Err(ConnectError::failed_precondition(format!("there are still {n} objects of kind {name}"))),
        }
    }
}

fn validate(kind: &mut v1::CustomKind) -> Result<(), String> {
    let mut seen = HashSet::from(["name", "namespace"]);
    for v1::Field { name, r#type, default, .. } in &mut kind.fields {
        let allowed = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
        if !name.starts_with(|c: char| c.is_ascii_alphabetic()) || !name.bytes().all(allowed) {
            return Err(format!("invalid field name {name:?}: letters, digits and '_', starting with a letter"));
        }
        if !seen.insert(name) {
            return Err(format!("field {name:?} is reserved or defined twice"));
        }
        if *r#type == FieldType::Unspecified {
            *r#type = FieldType::String.into();
        }
        if let Some(default) = default {
            *default = value(name, r#type.as_known(), default)?;
        }
    }
    Template::parse(&kind.template)?.sample(kind).map_err(|e| format!("template: {e}"))?;
    Ok(())
}

/// The canonical form of the value of a field.
fn value(field: &str, ty: Option<FieldType>, value: &str) -> Result<String, String> {
    match ty {
        Some(FieldType::Int) => value.parse().map(|n: i64| n.to_string()).ok(),
        Some(FieldType::Bool) => value.parse().map(|b: bool| b.to_string()).ok(),
        Some(FieldType::String) => Some(value.to_owned()),
        _ => return Err(format!("field {field}: unknown type")),
    }
    .ok_or_else(|| {
        format!(
            "field {field}: {value:?} is not {}",
            if ty == Some(FieldType::Int) { "an int" } else { "true or false" }
        )
    })
}

/// Checks the values of an object and fills the defaults.
pub(crate) fn fill(kind: &v1::CustomKind, spec: &mut buffa::Map<String, String>) -> Result<(), String> {
    let known: Vec<_> = kind.fields.iter().map(|f| f.name.as_str()).collect();
    if let Some(unknown) = spec.keys().find(|name| !known.contains(&name.as_str())) {
        return Err(format!("{} has no field {unknown:?}, only {}", kind.meta.name, known.join(", ")));
    }
    for field in &kind.fields {
        let name = &field.name;
        let set = spec.get(name).or(field.default.as_ref()).ok_or_else(|| format!("field {name} is required"))?;
        let set = value(name, field.r#type.as_known(), set)?;
        spec.insert(name.clone(), set);
    }
    Ok(())
}

api! { KindService for CustomKind {
    list: list_kinds -> ListKindsResponse,
    get: get_kind,
    watch: watch_kinds -> KindEvent,
    create: create_kind(CreateKindRequest.kind),
    update: update_kind,
    delete: delete_kind,
} }

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(fields: &[(&str, FieldType, Option<&str>)]) -> v1::CustomKind {
        let field = |(name, ty, default): &(&str, FieldType, Option<&str>)| v1::Field {
            name: (*name).into(),
            r#type: (*ty).into(),
            default: default.map(Into::into),
            ..Default::default()
        };
        v1::CustomKind { fields: fields.iter().map(field).collect(), ..Default::default() }
    }

    #[test]
    fn fields() {
        use FieldType as T;
        for (fields, ok) in [
            (
                &[("version", T::Unspecified, None), ("replicas", T::Int, Some("1")), ("tls", T::Bool, Some("true"))][..],
                true,
            ),
            (&[("a", T::String, None), ("a", T::Int, None)], false),
            (&[("name", T::String, None)], false),
            (&[("a-b", T::String, None)], false),
            (&[("1a", T::String, None)], false),
            (&[("n", T::Int, Some("many"))], false),
            (&[("b", T::Bool, Some("yes"))], false),
        ] {
            assert_eq!(validate(&mut kind(fields)).is_ok(), ok, "{fields:?}");
        }
    }

    #[test]
    fn values() {
        let kind = kind(&[
            ("version", FieldType::String, None),
            ("replicas", FieldType::Int, Some("1")),
            ("tls", FieldType::Bool, Some("false")),
        ]);
        for (set, want) in [
            (&[("version", "17")][..], Ok(["17", "1", "false"])),
            (&[("version", ""), ("replicas", "+03"), ("tls", "true")], Ok(["", "3", "true"])),
            (&[], Err("field version is required")),
            (&[("version", "17"), ("replicas", "x")], Err("field replicas: \"x\" is not an int")),
            (&[("version", "17"), ("tls", "1")], Err("field tls: \"1\" is not true or false")),
            (&[("version", "17"), ("size", "1")], Err(" has no field \"size\", only version, replicas, tls")),
        ] {
            let mut spec = set.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
            let got = fill(&kind, &mut spec).map(|()| ["version", "replicas", "tls"].map(|f| spec[f].clone()));
            assert_eq!(got.as_ref().map(|v| v.each_ref().map(|v| v.as_str())).map_err(|e| e.as_str()), want, "{set:?}");
        }
    }
}
