use anyhow::{Result, ensure};
use atellar_api::v1;
use clap::Subcommand;
use serde_json::Value;

use crate::kinds::{Namespace, Row, rewrite};
use crate::print::{age, yes_no};
use crate::spec::{Labels, label, labels, merge};
use crate::{Env, until_stopped};

// Not a doc comment, which clap would show in the help.
// The commands for the objects of custom kinds.
#[derive(Subcommand)]
pub enum Command {
    /// Create an object of a custom kind
    Create {
        kind: String,
        name: String,
        /// value of a field, FIELD=VALUE (repeatable)
        #[arg(long, value_parser = label)]
        set: Vec<(String, String)>,
        /// labels k=v
        #[arg(long, value_parser = labels)]
        label: Vec<Labels>,
        #[command(flatten)]
        ns: Namespace,
    },
    /// List the objects of a custom kind, or of all
    List {
        kind: Option<String>,
        /// label selector (k=v,k2=v2)
        #[arg(short = 'l', long)]
        selector: String,
        #[command(flatten)]
        ns: Namespace,
    },
    /// Show an object of a custom kind
    Get {
        kind: String,
        name: String,
        #[command(flatten)]
        ns: Namespace,
    },
    /// Change an object of a custom kind
    Update {
        kind: String,
        name: String,
        /// new value of a field, FIELD=VALUE (repeatable)
        #[arg(long, value_parser = label)]
        set: Vec<(String, String)>,
        /// field to set back to its default (repeatable)
        #[arg(long, value_name = "FIELD")]
        unset: Vec<String>,
        #[command(flatten)]
        ns: Namespace,
    },
    /// Delete objects of a custom kind and everything they own
    Delete {
        kind: String,
        #[arg(required = true, value_name = "NAME")]
        names: Vec<String>,
        #[command(flatten)]
        ns: Namespace,
    },
    /// Watch the objects of a custom kind change
    Watch {
        kind: String,
        /// label selector (k=v,k2=v2)
        #[arg(short = 'l', long)]
        selector: String,
        #[command(flatten)]
        ns: Namespace,
    },
}

impl Command {
    pub async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let objects = env.hub().await?.objects;
        let request = |kind, namespace, name| v1::ObjectRequest { kind, namespace, name, ..Default::default() };
        match self {
            Command::Create { kind, name, set, label, ns } => {
                let meta = v1::Meta { labels: merge(label), ..ns.meta(name) };
                let spec = set.into_iter().collect();
                let object = v1::CustomObject { meta: meta.into(), kind, spec, ..Default::default() };
                let req = v1::CreateObjectRequest { object: object.into(), ..Default::default() };
                env.print(&[objects.create_object(req).await?.into_owned()])
            }
            Command::List { kind, selector, ns } => {
                let req = v1::ListObjectsRequest {
                    kind: kind.unwrap_or_default(),
                    namespace: ns.namespace,
                    label_selector: selector,
                    ..Default::default()
                };
                env.print(&objects.list_objects(req).await?.into_owned().items)
            }
            Command::Get { kind, name, ns } => {
                let object = objects.get_object(request(kind, ns.namespace, name)).await?;
                env.print_json(&object.into_owned(), false)
            }
            Command::Update { kind, name, set, unset, ns } => {
                ensure!(!set.is_empty() || !unset.is_empty(), "give --set or --unset");
                let req = request(kind, ns.namespace, name);
                let change = |object: &mut v1::CustomObject| {
                    object.spec.retain(|field, _| !unset.contains(field));
                    object.spec.extend(set.iter().cloned());
                    Ok(())
                };
                let updated = rewrite(
                    async || Ok(objects.get_object(req.clone()).await?.into_owned()),
                    change,
                    async |object| Ok(objects.update_object(object).await?.into_owned()),
                );
                env.print(&[updated.await?])
            }
            Command::Delete { kind, names, ns } => {
                for name in names {
                    objects.delete_object(request(kind.clone(), ns.namespace.clone(), name.clone())).await?;
                    writeln!(env.out, "{name} deleted")?;
                }
                Ok(())
            }
            Command::Watch { kind, selector, ns } => {
                let req = v1::WatchObjectsRequest {
                    kind,
                    namespace: ns.namespace,
                    label_selector: selector,
                    ..Default::default()
                };
                let mut on_change = env.changes::<v1::CustomObject>();
                until_stopped(async {
                    let mut stream = objects.watch_objects(req).await?;
                    while let Some(event) = stream.message().await? {
                        let event = event.to_owned_message();
                        let object = event.object.into_option().unwrap_or_default();
                        on_change(event.r#type.as_known().unwrap_or_default(), object)?;
                    }
                    Ok(())
                })
                .await
            }
        }
    }
}

impl Row for v1::CustomObject {
    const COLUMNS: &'static [&'static str] = &["NAMESPACE", "KIND", "NAME", "SPEC", "READY", "MESSAGE", "AGE"];

    fn row(&self) -> Vec<String> {
        let mut spec: Vec<_> = self.spec.iter().map(|(field, value)| format!("{field}={value}")).collect();
        spec.sort();
        vec![
            self.meta.namespace.clone(),
            self.kind.clone(),
            self.meta.name.clone(),
            spec.join(","),
            yes_no(self.status.ready).into(),
            self.status.message.clone(),
            age(&self.meta),
        ]
    }

    /// The spec is a map here, but a message in other kinds.
    fn json(json: &mut Value, _: bool) {
        if let Some(spec) = json.get_mut("spec").and_then(Value::as_object_mut) {
            spec.sort_keys();
        }
    }
}
