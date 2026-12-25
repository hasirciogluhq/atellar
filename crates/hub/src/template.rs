//! The templates of custom kinds, see `CustomKind.template`, and the resources
//! that custom objects can own.

use std::collections::HashSet;

use atellar_api::ResourceKind;
use atellar_api::v1::{self, FieldType};
use atellar_store::Object;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use connectrpc::ConnectError;
use serde_json::{Map, Value};

use crate::Hub;
use crate::access::Access;
use crate::api::Api;

type Result<T, E = String> = std::result::Result<T, E>;

/// Evaluates an expression for each kind of resource that can be owned.
macro_rules! with_owned {
    ($resource:expr, |$o:ident| $value:expr, else $other:expr) => {
        match $resource {
            ResourceKind::Container($o) => $value,
            ResourceKind::Deployment($o) => $value,
            ResourceKind::DaemonSet($o) => $value,
            ResourceKind::Job($o) => $value,
            ResourceKind::CronJob($o) => $value,
            ResourceKind::Service($o) => $value,
            ResourceKind::Ingress($o) => $value,
            ResourceKind::NetworkPolicy($o) => $value,
            ResourceKind::AccessGrant($o) => $value,
            ResourceKind::Config($o) => $value,
            ResourceKind::Secret($o) => $value,
            _ => $other,
        }
    };
}

const NOT_OWNED: &str =
    "only workloads, Services, Ingresses, NetworkPolicies, AccessGrants, Configs and Secrets can be owned";

/// The table of an ownable resource.
pub(crate) fn table(resource: &ResourceKind) -> &'static str {
    fn of<T: Object>(_: &T) -> &'static str {
        T::KIND.table()
    }
    with_owned!(resource, |o| of(&**o), else "")
}

pub(crate) fn meta(resource: &ResourceKind) -> &v1::Meta {
    with_owned!(resource, |o| &o.meta, else buffa::DefaultInstance::default_instance())
}

pub(crate) fn spec(resource: &ResourceKind) -> Option<&v1::ContainerSpec> {
    with_owned!(resource, |o| Api::spec(&**o), else None)
}

/// [`Hub::apply`] for any ownable resource.
pub(crate) async fn apply(
    hub: &Hub,
    access: &Access,
    resource: &ResourceKind,
    write: bool,
) -> Result<(ResourceKind, bool), ConnectError> {
    with_owned!(resource, |o| {
        let (applied, changed) = hub.apply(access, &**o, write).await?;
        Ok((applied.into(), changed))
    }, else Err(ConnectError::invalid_argument(NOT_OWNED)))
}

/// Resources as JSON objects with one key, the kind.
pub(crate) struct Template(Vec<Map<String, Value>>);

/// What the expressions of a template stand for.
pub(crate) struct Values<'a, R> {
    pub name: &'a str,
    pub namespace: &'a str,
    pub fields: &'a buffa::Map<String, String>,
    /// The random value of a name.
    pub random: R,
}

impl Template {
    /// JSON is YAML, too.
    pub fn parse(text: &str) -> Result<Self> {
        if text.is_empty() {
            return Ok(Self(Vec::new()));
        }
        serde_saphyr::from_str(text).map(Self).map_err(|e| {
            let hint = if text.contains(": {{") { "; quote values that start with \"{{\"" } else { "" };
            format!("want a list of resources: {e}{hint}")
        })
    }

    /// The resources of an example object, to check the template and what it
    /// needs before there is any object.
    pub fn sample(&self, kind: &v1::CustomKind) -> Result<Vec<ResourceKind>> {
        let example = |field: &v1::Field| {
            let value = field.default.clone().unwrap_or_else(|| match field.r#type.as_known() {
                Some(FieldType::Int) => "1".to_owned(),
                Some(FieldType::Bool) => "true".to_owned(),
                _ => "x".to_owned(),
            });
            (field.name.clone(), value)
        };
        let fields = kind.fields.iter().map(example).collect();
        self.render("x", Values { name: "x", namespace: "x", fields: &fields, random: |_: &str| "x".to_owned() })
    }

    /// The resources of the object `owner`.
    pub fn render(&self, owner: &str, mut values: Values<'_, impl FnMut(&str) -> String>) -> Result<Vec<ResourceKind>> {
        let mut names = HashSet::new();
        let render = |resource: &Map<String, Value>| {
            let mut resource = Value::Object(resource.clone());
            let kind = resource.as_object().and_then(|r| r.keys().next()).cloned().unwrap_or_default();
            let rendered =
                values.fill(&mut resource, &mut Vec::new()).and_then(|()| parse(resource)).and_then(|mut resource| {
                    with_owned!(&mut resource, |o| {
                        let meta = o.meta.get_or_insert_default();
                        if meta.name.is_empty() {
                            values.name.clone_into(&mut meta.name);
                        }
                        values.namespace.clone_into(&mut meta.namespace);
                        owner.clone_into(&mut meta.owner);
                    }, else return Err(NOT_OWNED.to_owned()));
                    let name = &meta(&resource).name;
                    if !names.insert((table(&resource), name.clone())) {
                        return Err(format!("{name} is there twice"));
                    }
                    Ok(resource)
                });
            rendered.map_err(|e| format!("{kind}: {e}"))
        };
        self.0.iter().map(render).collect()
    }
}

/// Reads a resource and refuses fields that do not exist, which protojson
/// would ignore.
fn parse(mut value: Value) -> Result<ResourceKind> {
    if let Some(Value::Object(data)) = value.pointer_mut("/secret/data") {
        for value in data.values_mut() {
            if let Value::String(text) = value {
                *text = BASE64_STANDARD.encode(&text);
            }
        }
    }
    let parsed: v1::Resource = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
    let known = serde_json::to_value(&parsed).map_err(|e| e.to_string())?;
    if let Some(field) = unknown(&value, &known) {
        return Err(format!("there is no {field}"));
    }
    parsed.kind.ok_or_else(|| "a resource has one kind, such as deployment".to_owned())
}

/// The path of the first value of `given` that is missing in `known`, which
/// has no empty values and camel case names.
fn unknown(given: &Value, known: &Value) -> Option<String> {
    let empty = |v: &Value| match v {
        Value::Null | Value::Bool(false) => true,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty() || s == "0",
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        Value::Bool(true) => false,
    };
    match (given, known) {
        (Value::Object(given), known) => given.iter().filter(|(_, v)| !empty(v)).find_map(|(name, value)| match known
            .get(name)
            .or_else(|| known.get(camel_case(name)))
        {
            Some(known) => unknown(value, known).map(|rest| format!("{name}.{rest}")),
            None => Some(name.clone()),
        }),
        (Value::Array(given), Value::Array(known)) => given.iter().zip(known).find_map(|(g, k)| unknown(g, k)),
        _ => None,
    }
}

fn camel_case(name: &str) -> String {
    let mut parts = name.split('_');
    let first = parts.next().unwrap_or_default().to_owned();
    parts.fold(first, |name, part| {
        let (head, tail) = part.split_at_checked(1).unwrap_or_default();
        name + &head.to_ascii_uppercase() + tail
    })
}

impl<R: FnMut(&str) -> String> Values<'_, R> {
    /// Replaces the expressions in every string. `path` leads to `value`:
    /// names, and `None` for the elements of a list.
    fn fill(&mut self, value: &mut Value, path: &mut Vec<Option<String>>) -> Result<()> {
        match value {
            Value::String(text) => {
                let Some(filled) = self.replace(text, path)? else { return Ok(()) };
                *value = match filled.as_str() {
                    "true" | "false" if is_bool(path) => Value::Bool(filled == "true"),
                    _ => Value::String(filled),
                };
            }
            Value::Array(values) => {
                path.push(None);
                values.iter_mut().try_for_each(|v| self.fill(v, path))?;
                path.pop();
            }
            Value::Object(values) => {
                for (name, value) in values {
                    path.push(Some(name.clone()));
                    self.fill(value, path)?;
                    path.pop();
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// `None` when there is no expression in `text`.
    fn replace(&mut self, text: &str, path: &[Option<String>]) -> Result<Option<String>> {
        let Some((before, mut rest)) = text.split_once("{{") else { return Ok(None) };
        // Whoever saves the template must have the scopes of the role.
        if matches!(path, [.., Some(spec), Some(role)] if spec == "spec" && role == "role") {
            return Err("a role cannot depend on the object".to_owned());
        }
        let mut filled = before.to_owned();
        loop {
            let (expression, after) = rest.split_once("}}").ok_or_else(|| format!("missing \"}}}}\" in {text:?}"))?;
            filled += &self.lookup(expression.trim(), path)?;
            let Some((between, next)) = after.split_once("{{") else { return Ok(Some(filled + after)) };
            filled += between;
            rest = next;
        }
    }

    fn lookup(&mut self, expression: &str, path: &[Option<String>]) -> Result<String> {
        match (expression, expression.strip_prefix("random.")) {
            ("name", _) => Ok(self.name.to_owned()),
            ("namespace", _) => Ok(self.namespace.to_owned()),
            (_, Some(name)) if path.first().is_some_and(|kind| kind.as_deref() == Some("secret")) => {
                Ok((self.random)(name))
            }
            (_, Some(_)) => Err(format!("{expression} can only be used in a secret; refer to that secret here")),
            _ => self.fields.get(expression).cloned().ok_or_else(|| format!("there is no field {expression:?}")),
        }
    }
}

/// Whether the API has a bool at `path`; everything else can be a string.
fn is_bool(path: &[Option<String>]) -> bool {
    let value = path.iter().rfold(Value::Bool(true), |inner, step| match step {
        Some(name) => Value::Object([(name.clone(), inner)].into_iter().collect()),
        None => Value::Array(vec![inner]),
    });
    serde_json::from_value::<v1::Resource>(value).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const POSTGRES: &str = r#"
- secret:
    data: {password: "{{ random.password }}", url: "postgres://{{ name }}.{{namespace}}:5432"}
- deployment:
    replicas: "{{ replicas }}"
    template:
      labels: {app: "{{ name }}"}
      spec:
        image: postgres:{{ version }}
        host_network: "{{ host }}"
        env:
          - {name: POSTGRES_PASSWORD, secret: {name: "{{ name }}", key: password}}
          - {name: HOST, value: "{{ host }}"}
- service:
    meta: {name: "{{ name }}-db"}
    selector: {app: "{{ name }}"}
    ports: [{port: 5432}]
"#;

    fn render(text: &str) -> Result<Vec<ResourceKind>> {
        let fields = [("version", "17"), ("replicas", "2"), ("host", "true"), ("evil", "x\", \"image\": \"y")];
        let fields = fields.into_iter().map(|(k, v)| (k.to_owned(), v.to_owned())).collect();
        let values = Values { name: "mydb", namespace: "shop", fields: &fields, random: |n: &str| format!("r-{n}") };
        Template::parse(text)?.render("postgres/mydb", values)
    }

    #[test]
    fn renders_resources() {
        let resources = render(POSTGRES).unwrap();
        let [ResourceKind::Secret(secret), ResourceKind::Deployment(d), ResourceKind::Service(service)] = &*resources
        else {
            panic!("{resources:?}")
        };
        assert_eq!(secret.data["password"], b"r-password");
        assert_eq!(secret.data["url"], b"postgres://mydb.shop:5432");
        assert_eq!(
            (d.replicas, d.template.spec.image.as_str(), d.template.spec.host_network),
            (2, "postgres:17", true)
        );
        let env = serde_json::to_value(&d.template.spec.env).unwrap();
        assert_eq!(env[1]["value"], "true");
        for (meta, name) in [(&secret.meta, "mydb"), (&d.meta, "mydb"), (&service.meta, "mydb-db")] {
            assert_eq!((&*meta.name, &*meta.namespace, &*meta.owner), (name, "shop", "postgres/mydb"));
        }
    }

    #[test]
    fn values_stay_values() {
        let resources = render(r#"[{"config": {"data": {"a": "{{ evil }}"}}}]"#).unwrap();
        let [ResourceKind::Config(config)] = &*resources else { panic!("{resources:?}") };
        assert_eq!((config.data.len(), config.data["a"].as_str()), (1, "x\", \"image\": \"y"));
    }

    #[test]
    fn mistakes() {
        for (template, want) in [
            ("a: b", "want a list"),
            ("- config:\n    data:\n      a: {{ version }}", "quote values"),
            ("- config: {data: {a: '{{ size }}'}}", "config: there is no field \"size\""),
            ("- config: {data: {a: '{{ version'}}", "missing \"}}\""),
            ("- config: {data: {a: '{{ random.x }}'}}", "only be used in a secret"),
            (
                "- deployment: {template: {spec: {image: a, comand: [x]}}}",
                "there is no deployment.template.spec.comand",
            ),
            ("- deployment: {template: {spec: {image: a, role: '{{ version }}'}}}", "role cannot depend"),
            ("- deployment: {replicas: many}", "deployment: "),
            ("- node: {}", "node: only workloads"),
            ("- {}", "one kind"),
            ("- config: {data: {a: b}}\n- config: {data: {a: c}}", "mydb is there twice"),
        ] {
            let e = render(template).unwrap_err();
            assert!(e.contains(want), "{template}: {e}");
        }
        assert_eq!(render("").unwrap(), []);
    }
}
