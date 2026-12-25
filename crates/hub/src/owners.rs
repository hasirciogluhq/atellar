//! Keeps what custom objects own: creates and repairs the resources of
//! templates, and deletes what lost its owner. Every Hub does this; the second
//! one to look finds nothing left to do.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Result, anyhow};
use atellar_api::{ResourceKind, v1};
use atellar_auth::new_secret;
use atellar_events::{Queue, Subscription};
use atellar_store::{AnyObject, Error, Event, Kind, ListOptions};
use futures::future::join_all;
use tokio::time::sleep;

use crate::Hub;
use crate::access::Access;
use crate::api::Api;
use crate::kinds::fill;
use crate::template::{Template, Values, apply, meta, table};

const RETRY: Duration = Duration::from_secs(1);
/// How many owners are worked on at the same time.
const WORKERS: usize = 16;

/// The namespace and stored name of a custom object.
type Owner = (String, String);

/// The names of the resources each owner has.
#[derive(Default)]
struct Owned(Mutex<HashMap<Owner, HashSet<(Kind, String)>>>);

impl Owned {
    /// Notes a change and returns the owner of the object.
    fn note(&self, object: &AnyObject, deleted: bool) -> Option<Owner> {
        let meta = object.meta();
        if meta.owner.is_empty() {
            return None;
        }
        let owner = (meta.namespace.clone(), meta.owner.clone());
        let mut owned = self.0.lock().unwrap();
        let resources = owned.entry(owner.clone()).or_default();
        let resource = (object.kind(), meta.name.clone());
        if deleted {
            resources.remove(&resource);
        } else {
            resources.insert(resource);
        }
        if resources.is_empty() {
            owned.remove(&owner);
        }
        Some(owner)
    }

    fn of(&self, owner: &Owner) -> HashSet<(Kind, String)> {
        self.0.lock().unwrap().get(owner).cloned().unwrap_or_default()
    }
}

impl Hub {
    pub(crate) async fn keep_owned(&self) {
        loop {
            // Subscribed before everything is read, so no change is lost.
            if let Err(e) = self.follow_owners(self.store.subscribe()).await {
                tracing::warn!("follow custom objects: {e:#}");
                sleep(RETRY).await;
            }
        }
    }

    /// Ends when events were lost.
    async fn follow_owners(&self, mut events: Subscription<Event>) -> Result<()> {
        let (owned, queue) = (Owned::default(), Queue::default());
        for &kind in Kind::ALL.iter().filter(|k| k.namespaced() && **k != Kind::Events) {
            for object in self.store.list(kind, &ListOptions::default()).await? {
                if kind == Kind::Objects {
                    queue.add(key(object.meta()));
                }
                owned.note(&object, false).into_iter().for_each(|owner| queue.add(owner));
            }
        }
        let follow = async {
            while let Some(event) = events.recv().await {
                let Some(object) = event.object else { continue };
                match &object {
                    AnyObject::Objects(o) => queue.add(key(&o.meta)),
                    AnyObject::Kinds(kind) => {
                        let of_kind = ListOptions::field("kind", &kind.meta.name);
                        for object in self.store.list(Kind::Objects, &of_kind).await? {
                            queue.add(key(object.meta()));
                        }
                    }
                    _ => {}
                }
                let deleted = event.ty == v1::EventType::Deleted;
                owned.note(&object, deleted).into_iter().for_each(|owner| queue.add(owner));
            }
            Ok(())
        };
        let work = queue.run(WORKERS, |owner| {
            let owned = &owned;
            async move {
                let result = self.keep_resources(&owner, owned).await;
                if let Err(e) = &result {
                    tracing::warn!(namespace = owner.0, object = owner.1, "keep its resources: {e:#}");
                }
                result.is_ok()
            }
        });
        tokio::select! {
            ended = follow => ended,
            () = work => Ok(()),
        }
    }

    /// Brings the resources of one owner in line with it.
    async fn keep_resources(&self, owner: &Owner, owned: &Owned) -> Result<()> {
        let (namespace, name) = owner;
        let Some(object) = self.table::<v1::CustomObject>().find(namespace, name).await? else {
            return self.delete_owned(owner, owned.of(owner)).await;
        };
        let Some(kind) = self.table::<v1::CustomKind>().find("", &object.kind).await? else { return Ok(()) };
        // An operator does it.
        if kind.template.is_empty() {
            return Ok(());
        }
        let result = match self.render(&kind, &object).await {
            Ok(resources) => self.apply_all(owner, &resources, owned).await,
            Err(e) => Err(e),
        };
        let status = match &result {
            Ok(waiting) => {
                v1::ObjectStatus { ready: waiting.is_empty(), message: waiting.clone(), ..Default::default() }
            }
            Err(e) => v1::ObjectStatus { message: format!("{e:#}"), ..Default::default() },
        };
        self.change(&object.meta, |o: &mut v1::CustomObject| {
            let changed = o.status.as_option() != Some(&status);
            o.status = status.clone().into();
            changed
        })
        .await?;
        result.map(drop)
    }

    /// The resources that the template makes for an object. New random values
    /// are stored in the object first.
    async fn render(&self, kind: &v1::CustomKind, object: &v1::CustomObject) -> Result<Vec<ResourceKind>> {
        let mut fields = object.spec.clone();
        // It may have values of fields that were removed since.
        fields.retain(|name, _| kind.fields.iter().any(|f| f.name == *name));
        fill(kind, &mut fields).map_err(|e| anyhow!(e))?;
        let template = Template::parse(&kind.template).map_err(|e| anyhow!(e))?;
        let meta = &object.meta;
        let mut random = object.random.clone();
        loop {
            let mut known = HashMap::new();
            for (name, sealed) in &random {
                known.insert(name.as_str(), String::from_utf8(self.crypt.open(sealed)?)?);
            }
            let mut missing = HashSet::new();
            let values = Values {
                name: meta.name.split_once('/').map_or("", |(_, name)| name),
                namespace: &meta.namespace,
                fields: &fields,
                random: |name: &str| {
                    known.get(name).cloned().unwrap_or_else(|| {
                        missing.insert(name.to_owned());
                        String::new()
                    })
                },
            };
            let resources = template.render(&meta.name, values).map_err(|e| anyhow!(e))?;
            if missing.is_empty() {
                return Ok(resources);
            }
            let objects = self.table::<v1::CustomObject>();
            let stored = objects.mutate(&meta.namespace, &meta.name, |o| {
                for name in &missing {
                    // Another Hub may have stored one meanwhile.
                    let new = || self.crypt.seal(&new_secret().as_bytes()[..32]);
                    o.random.entry(name.clone()).or_insert_with(new);
                }
                true
            });
            random.clone_from(&stored.await?.random);
        }
    }

    /// Creates and changes the resources and deletes other ones the owner has.
    /// Returns what is not ready yet.
    async fn apply_all(&self, owner: &Owner, resources: &[ResourceKind], owned: &Owned) -> Result<String> {
        let access = Access::system(&owner.0);
        let applied = join_all(resources.iter().map(async |resource| {
            let name = format!("{} {}", table(resource), meta(resource).name);
            let (applied, _) = apply(self, &access, resource, true).await.map_err(|e| anyhow!("{name}: {e}"))?;
            Ok(if ready(&applied) { String::new() } else { format!("waiting for {name}") })
        }));
        let waiting = applied.await.into_iter().collect::<Result<Vec<_>>>()?;
        let mut other = owned.of(owner);
        other.retain(|(kind, name)| !resources.iter().any(|r| table(r) == kind.table() && meta(r).name == *name));
        self.delete_owned(owner, other).await?;
        Ok(waiting.into_iter().find(|w| !w.is_empty()).unwrap_or_default())
    }

    async fn delete_owned(&self, owner: &Owner, resources: HashSet<(Kind, String)>) -> Result<()> {
        for (kind, name) in resources {
            match self.store.get(kind, &owner.0, &name).await {
                // The name may be used by another object now.
                Ok(object) if object.meta().owner == owner.1 => {
                    if let AnyObject::DaemonSets(daemon_set) = &object {
                        daemon_set.remove(self).await?;
                    }
                    self.discard(kind, &owner.0, &name).await?;
                    if let AnyObject::Secrets(secret) = &object {
                        secret.written(self).await;
                    }
                }
                Ok(_) | Err(Error::NotFound) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}

fn key(meta: &v1::Meta) -> Owner {
    (meta.namespace.clone(), meta.name.clone())
}

/// Whether the containers of a resource are up.
fn ready(resource: &ResourceKind) -> bool {
    match resource {
        ResourceKind::Container(c) => c.status.ready,
        ResourceKind::Deployment(d) => d.status.ready_replicas >= d.replicas && d.status.updated_replicas >= d.replicas,
        ResourceKind::DaemonSet(d) => d.status.desired > 0 && d.status.ready >= d.status.desired,
        _ => true,
    }
}
