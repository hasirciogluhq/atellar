use anyhow::{Context, Result, bail, ensure};
use atellar_api::v1;
use clap::Subcommand;

use crate::Env;
use crate::kinds::{self, kind};
use crate::print::{age, enum_name, yes_no};
use crate::spec::parse_enum;

kind!(CustomKind: "kinds", Verb, kinds {
    list_kinds, watch_kinds, get get_kind, update update_kind, delete delete_kind
}, |k| {
    "NAME": k.meta.name,
    "FIELDS": k.fields.iter().map(show).collect::<Vec<_>>().join(","),
    "TEMPLATE": yes_no(!k.template.is_empty()),
    "AGE": age(&k.meta),
});

#[derive(Subcommand)]
pub enum Verb {
    /// Define a kind of objects
    Create {
        name: String,
        /// NAME=string|int|bool[:DEFAULT], required without a default (repeatable)
        #[arg(long, value_parser = field)]
        field: Vec<v1::Field>,
        /// YAML or JSON file with the resources every object owns
        #[arg(long, value_name = "PATH")]
        template: String,
    },
    /// Change a kind; its objects follow a new template at once
    Update {
        name: String,
        /// field to add or change, as in create (repeatable)
        #[arg(long, value_parser = field)]
        field: Vec<v1::Field>,
        /// field to remove (repeatable)
        #[arg(long, value_name = "NAME")]
        remove_field: Vec<String>,
        /// file with the new template
        #[arg(long, value_name = "PATH")]
        template: String,
    },
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        match self {
            Verb::Create { name, field, template } => {
                let kind = v1::CustomKind {
                    meta: v1::Meta { name, ..Default::default() }.into(),
                    fields: field,
                    template: read(&template)?.unwrap_or_default(),
                    ..Default::default()
                };
                let req = v1::CreateKindRequest { kind: kind.into(), ..Default::default() };
                let created = env.hub().await?.kinds.create_kind(req).await?;
                env.print(&[created.into_owned()])
            }
            Verb::Update { name, field, remove_field, template } => {
                let template = read(&template)?;
                env.update("", &name, |kind: &mut v1::CustomKind| {
                    for name in &remove_field {
                        let at = kind.fields.iter().position(|f| f.name == *name);
                        kind.fields.remove(at.with_context(|| format!("there is no field {name:?}"))?);
                    }
                    for new in &field {
                        match kind.fields.iter_mut().find(|f| f.name == new.name) {
                            Some(old) => old.clone_from(new),
                            None => kind.fields.push(new.clone()),
                        }
                    }
                    if let Some(template) = &template {
                        kind.template.clone_from(template);
                    }
                    Ok(())
                })
                .await
            }
        }
    }
}

fn read(path: &str) -> Result<Option<String>> {
    if path.is_empty() {
        return Ok(None);
    }
    std::fs::read_to_string(path).map(Some).with_context(|| path.to_owned())
}

/// Reads NAME=TYPE[:DEFAULT].
fn field(s: &str) -> Result<v1::Field> {
    let Some((name, ty)) = s.split_once('=') else { bail!("{s:?}: want NAME=TYPE[:DEFAULT]") };
    ensure!(!name.is_empty(), "{s:?}: the name is missing");
    let (ty, default) = ty.split_once(':').map_or((ty, None), |(ty, default)| (ty, Some(default.to_owned())));
    let ty: v1::FieldType = parse_enum(ty)?;
    Ok(v1::Field { name: name.into(), r#type: ty.into(), default, ..Default::default() })
}

/// The field as [`field`] reads it.
fn show(field: &v1::Field) -> String {
    let default = field.default.as_ref().map(|d| format!(":{d}")).unwrap_or_default();
    format!("{}={}{default}", field.name, enum_name(field.r#type))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields() {
        for (input, default) in [
            ("version=string", None),
            ("replicas=int:1", Some("1")),
            ("tls=bool:true", Some("true")),
            ("url=string:http://a", Some("http://a")),
            ("note=string:", Some("")),
        ] {
            let field = field(input).unwrap();
            assert_eq!((show(&field).as_str(), field.default.as_deref()), (input, default));
        }
        for input in ["version", "=string", "a=float", "a="] {
            assert!(field(input).is_err(), "{input}");
        }
    }
}
