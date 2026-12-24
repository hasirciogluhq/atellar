use anyhow::Result;
use atellar_api::v1;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use clap::Subcommand;
use serde_json::Value;

use crate::Env;
use crate::configs::{self, versioned};
use crate::kinds::{self, kind};
use crate::print::age;

kind!(Secret: namespaced "secrets", Verb, secrets {
    list_secrets, watch_secrets, get get_secret, update update_secret, delete delete_secret
}, |s| {
    "NAMESPACE": s.meta.namespace,
    "NAME": s.meta.name,
    "KEYS": s.data.len(),
    "VERSION": s.history.last().map_or(0, |r| r.version),
    "AGE": age(&s.meta),
}, json show);

versioned!(Secret, secrets {
    create_secret(CreateSecretRequest.secret), rollback_secret(RollbackSecretRequest)
}, |_: &str, value| Ok::<_, anyhow::Error>(value));

#[derive(Subcommand)]
pub enum Verb {
    #[command(flatten)]
    Data(configs::Verb),
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let Verb::Data(verb) = self;
        verb.run_on::<v1::Secret>(env).await
    }
}

/// Hides the values in the JSON of a Secret, or decodes those of the current
/// version; the Hub never returns older ones.
fn show(secret: &mut Value, values: bool) {
    let data = |object: &mut Value, show: bool| {
        let entries = object.get_mut("data").and_then(Value::as_object_mut);
        for value in entries.into_iter().flat_map(|entries| entries.values_mut()) {
            let encoded = value.as_str().unwrap_or_default();
            let text = BASE64_STANDARD.decode(encoded).ok().and_then(|bytes| String::from_utf8(bytes).ok());
            *value = match show {
                true => text.unwrap_or_else(|| format!("base64:{encoded}")),
                false => "<hidden>".to_owned(),
            }
            .into();
        }
    };
    data(secret, values);
    let history = secret.get_mut("history").and_then(Value::as_array_mut);
    history.into_iter().flatten().for_each(|version| data(version, false));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn values_are_hidden() {
        let secret = json!({ "data": { "a": "aGk=", "b": "/w==" }, "history": [{ "data": { "a": "" } }] });
        for (values, a, b) in [(false, "<hidden>", "<hidden>"), (true, "hi", "base64:/w==")] {
            let mut shown = secret.clone();
            show(&mut shown, values);
            assert_eq!(shown, json!({ "data": { "a": a, "b": b }, "history": [{ "data": { "a": "<hidden>" } }] }));
        }
    }
}
