//! SDK for operators. The author writes one function that brings a custom
//! object to life, and [`run`] calls it whenever the object or something it
//! owns changed, never twice at the same time for the same object, again with
//! growing pauses when it failed, and now and then without a reason. What the
//! function applies through [`Context::apply`] belongs to the object: the Hub
//! deletes it together with the object.
//!
//! See `examples/redis.rs` and `docs/operators.md`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context as _, bail};
use atellar_api::ResourceKind;
use atellar_api::v1::EventType;
use atellar_events::Queue;
use serde::de::DeserializeOwned;
use tokio::fs;
use tokio::time::{MissedTickBehavior, interval};

pub use anyhow::{Error, Result};
pub use atellar_api::v1;
pub use atellar_client::Client;

/// What the function returns: whether the object is ready, a message, and
/// values that its users need, such as an address.
pub type Status = v1::ObjectStatus;

/// Labels and selectors of resources.
pub type Labels = buffa::Map<String, String>;

/// How often every object is looked at without a change.
const RESYNC_EVERY: Duration = Duration::from_secs(300);
/// The credential of a container changes every hour and is valid for two.
const READ_TOKEN_EVERY: Duration = Duration::from_secs(60);
/// How many objects are worked on at the same time.
const WORKERS: usize = 16;

/// The object is ready.
pub fn ready() -> Status {
    Status { ready: true, ..Default::default() }
}

/// The object is not ready yet; `message` says why.
pub fn waiting(message: impl Into<String>) -> Status {
    Status { message: message.into(), ..Default::default() }
}

/// A custom object with its fields as the author's type.
#[derive(Clone, Debug)]
pub struct Object<S> {
    pub meta: v1::Meta,
    pub spec: S,
    /// What the function returned last.
    pub status: Status,
}

/// What the function works with.
#[derive(Clone)]
pub struct Context {
    /// Calls the Hub with the rights of the operator.
    pub hub: Client,
    namespace: String,
    name: String,
    /// `<kind>/<name>`.
    owner: String,
}

/// A resource an object can own.
pub trait Owned: Into<ResourceKind> {
    #[doc(hidden)]
    fn meta_mut(&mut self) -> &mut v1::Meta;
    #[doc(hidden)]
    fn from_kind(kind: ResourceKind) -> Option<Self>;
}

macro_rules! owned {
    ($($kind:ident),*) => {$(
        impl Owned for v1::$kind {
            fn meta_mut(&mut self) -> &mut v1::Meta {
                self.meta.get_or_insert_default()
            }

            fn from_kind(kind: ResourceKind) -> Option<Self> {
                match kind {
                    ResourceKind::$kind(o) => Some(*o),
                    _ => None,
                }
            }
        }
    )*};
}
owned!(Container, Deployment, DaemonSet, Job, CronJob, Service, Ingress, NetworkPolicy, AccessGrant, Config, Secret);

impl Context {
    /// Creates `resource` or changes it where it differs, and returns it as it
    /// is now, with its status. It gets the name of the object unless it has
    /// one.
    pub async fn apply<R: Owned>(&self, mut resource: R) -> Result<R> {
        let meta = resource.meta_mut();
        if meta.name.is_empty() {
            meta.name.clone_from(&self.name);
        }
        meta.namespace.clone_from(&self.namespace);
        meta.owner.clone_from(&self.owner);
        let request = v1::ApplyRequest { resource: atellar_api::resource(resource).into(), ..Default::default() };
        let applied = self.hub.objects.apply(request).await?.into_owned().kind;
        applied.and_then(R::from_kind).context("the Hub returned another resource")
    }
}

/// Runs the operator of `kind` until the process ends. The Hub and the
/// credential come from the environment, which Atellar sets in containers with
/// a role; elsewhere `ATELLAR_HUB`, `ATELLAR_CA` (PEM) and `ATELLAR_TOKEN` do.
/// Logs go to the standard error output.
pub async fn run<S, F, Fut>(kind: &str, reconcile: F) -> Result<()>
where
    S: DeserializeOwned,
    F: Fn(Context, Object<S>) -> Fut,
    Fut: Future<Output = Result<Status>>,
{
    let _ = tracing_subscriber::fmt().with_writer(std::io::stderr).try_init();
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let (Some(hub), Some(ca)) = (var("ATELLAR_HUB"), var("ATELLAR_CA")) else {
        bail!("ATELLAR_HUB and ATELLAR_CA are not set; run this in a container with a role (--role)");
    };
    let token_file = var("ATELLAR_TOKEN_FILE").map(PathBuf::from);
    let client = Client::new(&hub, &var("ATELLAR_TOKEN").unwrap_or_default(), &ca)?;
    let read_token = async {
        let Some(path) = token_file else { return std::future::pending().await };
        let mut tick = interval(READ_TOKEN_EVERY);
        loop {
            tick.tick().await;
            match fs::read_to_string(&path).await {
                Ok(token) => client.credential.set(token),
                Err(e) => tracing::warn!("read {}: {e}", path.display()),
            }
        }
    };
    let namespace = var("ATELLAR_NAMESPACE").unwrap_or_default();
    tokio::select! {
        // First, so the first call has a credential.
        biased;
        () = read_token => Ok(()),
        () = run_with(client.clone(), &namespace, kind, reconcile) => Ok(()),
    }
}

/// The namespace and name of an object.
type Key = (String, String);

/// Like [`run`] with a client of the author, for the objects of one namespace,
/// or of all with an empty one. Runs until dropped.
pub async fn run_with<S, F, Fut>(hub: Client, namespace: &str, kind: &str, reconcile: F)
where
    S: DeserializeOwned,
    F: Fn(Context, Object<S>) -> Fut,
    Fut: Future<Output = Result<Status>>,
{
    let objects: Mutex<HashMap<Key, v1::CustomObject>> = Mutex::default();
    let queue = Queue::default();
    let watch = atellar_stream::follow(vec![kind.to_owned()], |_| watch(&hub, namespace, kind, &objects, &queue));
    let resync = async {
        let mut tick = interval(RESYNC_EVERY);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            objects.lock().unwrap().keys().for_each(|key| queue.add(key.clone()));
        }
    };
    let work = queue.run(WORKERS, |key: Key| {
        // Deleted; the Hub deletes what it owned.
        let object = objects.lock().unwrap().get(&key).cloned();
        let (hub, reconcile) = (&hub, &reconcile);
        async move {
            let Some(object) = object else { return true };
            let result = one(hub, object, reconcile).await;
            if let Err(e) = &result {
                tracing::warn!(namespace = key.0, name = key.1, "{e:#}");
            }
            result.is_ok()
        }
    });
    tokio::select! {
        never = watch => never,
        () = resync => {}
        () = work => {}
    }
}

/// Follows the objects until the stream breaks.
async fn watch(
    hub: &Client,
    namespace: &str,
    kind: &str,
    objects: &Mutex<HashMap<Key, v1::CustomObject>>,
    queue: &Queue<Key>,
) -> Result<()> {
    let request = v1::WatchObjectsRequest {
        kind: kind.to_owned(),
        namespace: namespace.to_owned(),
        owned: true,
        ..Default::default()
    };
    let mut events = hub.objects.watch_objects(request).await?;
    // The objects of the first snapshot: others were deleted before it.
    let mut present = Some(HashSet::new());
    while let Some(event) = events.message().await? {
        let event = event.to_owned_message();
        let Some(object) = event.object.into_option() else {
            if let Some(present) = present.take() {
                objects.lock().unwrap().retain(|key, _| present.contains(key));
            }
            continue;
        };
        let key = (object.meta.namespace.clone(), object.meta.name.clone());
        if event.r#type == EventType::Deleted {
            objects.lock().unwrap().remove(&key);
            continue;
        }
        if let Some(present) = &mut present {
            present.insert(key.clone());
        }
        objects.lock().unwrap().insert(key.clone(), object);
        queue.add(key);
    }
    Ok(())
}

/// Calls the function for one object and stores the status.
async fn one<S, F, Fut>(hub: &Client, object: v1::CustomObject, reconcile: F) -> Result<()>
where
    S: DeserializeOwned,
    F: Fn(Context, Object<S>) -> Fut,
    Fut: Future<Output = Result<Status>>,
{
    let v1::CustomObject { meta, kind, spec, status, .. } = object;
    let (meta, status) = (meta.into_option().unwrap_or_default(), status.into_option().unwrap_or_default());
    let (namespace, name) = (meta.namespace.clone(), meta.name.clone());
    let result = match parse(&spec) {
        Ok(spec) => {
            let (namespace, name) = (namespace.clone(), name.clone());
            let context = Context { hub: hub.clone(), namespace, owner: format!("{kind}/{name}"), name };
            reconcile(context, Object { meta, spec, status: status.clone() }).await
        }
        Err(e) => Err(e),
    };
    let new = result.as_ref().map_or_else(|e| waiting(format!("{e:#}")), Status::clone);
    if new != status {
        let request = v1::UpdateObjectStatusRequest { kind, namespace, name, status: new.into(), ..Default::default() };
        hub.objects.update_object_status(request).await?;
    }
    result.map(drop)
}

/// The fields of an object, which are text, as the author's type.
fn parse<S: DeserializeOwned>(spec: &impl serde::Serialize) -> Result<S> {
    serde_urlencoded::from_str(&serde_urlencoded::to_string(spec)?).context("the fields do not fit the operator's type")
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Postgres {
        version: String,
        replicas: i32,
        tls: bool,
        note: Option<String>,
    }

    #[test]
    fn fields_become_the_type() {
        let parse =
            |fields: &[(&str, &str)]| parse::<Postgres>(&fields.iter().copied().collect::<HashMap<_, _>>()).ok();
        let want = Postgres { version: "17 & more=x".into(), replicas: 3, tls: true, note: None };
        let fields = [("version", "17 & more=x"), ("replicas", "3"), ("tls", "true"), ("new", "field")];
        assert_eq!(parse(&fields), Some(want));
        assert_eq!(parse(&fields[..2]), None);
    }
}
