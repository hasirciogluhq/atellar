//! Stores what Managers report about their clusters.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::anyhow;
use atellar_api::{ResourceKind, v1};
use atellar_store::{Kind, ListOptions, Object, Result};
use atellar_stream::{Update, object_key};

use crate::Hub;
use crate::kinds::take_status;

/// The metadata of an object a Manager created.
fn reported_meta(meta: &v1::Meta) -> v1::Meta {
    v1::Meta {
        name: meta.name.clone(),
        namespace: meta.namespace.clone(),
        labels: meta.labels.clone(),
        ..Default::default()
    }
}

/// Replaces `*stored` and returns whether that changed it.
fn replace<T: PartialEq>(stored: &mut T, new: T) -> bool {
    let changed = *stored != new;
    *stored = new;
    changed
}

impl Hub {
    /// Stores one change of a Manager's state.
    pub(crate) async fn apply_state(&self, cluster: &str, update: &Update) -> Result<()> {
        let Some(put) = &update.put else {
            return match update.old.as_ref().and_then(|old| old.kind.as_ref()) {
                Some(ResourceKind::Container(c)) => self.container_gone(cluster, &c.meta).await,
                Some(ResourceKind::Segment(s)) => self.discard(Kind::Segments, "", &s.meta.name).await,
                Some(ResourceKind::Path(p)) => self.discard(Kind::Paths, "", &p.meta.name).await,
                _ => Ok(()),
            };
        };
        match &put.kind {
            Some(ResourceKind::Node(reported)) => {
                self.change(&reported.meta, |n: &mut v1::Node| {
                    let mut status = reported.status.clone();
                    status.get_or_insert_default().backbone_ip.clone_from(&n.status.backbone_ip);
                    n.cluster == cluster && replace(&mut n.status, status)
                })
                .await?;
            }
            Some(ResourceKind::Container(c)) => self.store_container(cluster, c).await?,
            Some(ResourceKind::Segment(s)) => {
                let exists = self.change(&s.meta, |stored: &mut v1::Segment| {
                    let (meta, trusted) = (stored.meta.clone(), stored.trusted);
                    replace(stored, v1::Segment { meta, trusted, cluster: cluster.to_owned(), ..(**s).clone() })
                });
                if !exists.await? {
                    let meta = v1::Meta { name: s.meta.name.clone(), ..Default::default() }.into();
                    let new = v1::Segment { meta, trusted: false, cluster: cluster.to_owned(), ..(**s).clone() };
                    self.create_missing(new).await?;
                }
            }
            Some(ResourceKind::Path(p)) => {
                let exists = self.change(&p.meta, |stored: &mut v1::Path| {
                    let (meta, r#override) = (stored.meta.clone(), stored.r#override.clone());
                    replace(stored, v1::Path { meta, r#override, ..(**p).clone() })
                });
                if !exists.await? {
                    let meta = v1::Meta { name: p.meta.name.clone(), ..Default::default() }.into();
                    self.create_missing(v1::Path { meta, r#override: None.into(), ..(**p).clone() }).await?;
                }
            }
            Some(ResourceKind::Deployment(reported)) => {
                let mut event = None;
                self.change(&reported.meta, |d: &mut v1::Deployment| {
                    if d.status.cluster != cluster {
                        return false;
                    }
                    let (changed, failed) = take_status(d, &reported.status);
                    event = failed;
                    changed
                })
                .await?;
                if let Some(event) = event {
                    self.store_event(cluster, event).await?;
                }
            }
            Some(ResourceKind::DaemonSet(d)) => self.daemon_set_status(cluster, d).await?,
            Some(ResourceKind::Job(j)) => {
                let exists = self.change(&j.meta, |stored: &mut v1::Job| {
                    stored.status.cluster == cluster && replace(&mut stored.status, j.status.clone())
                });
                // Started by a CronJob.
                if !exists.await? && !j.owner.is_empty() {
                    let mut job = v1::Job { meta: reported_meta(&j.meta).into(), ..(**j).clone() };
                    cluster.clone_into(&mut job.status.get_or_insert_default().cluster);
                    self.create_missing(job).await?;
                }
            }
            Some(ResourceKind::CronJob(reported)) => {
                self.change(&reported.meta, |c: &mut v1::CronJob| {
                    let mut status = reported.status.clone();
                    status.get_or_insert_default().cluster.clone_from(&c.status.cluster);
                    c.status.cluster == cluster && replace(&mut c.status, status)
                })
                .await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Stores a container's state. Containers the Manager created for workloads
    /// appear in the Hub this way.
    async fn store_container(&self, cluster: &str, c: &v1::Container) -> Result<()> {
        if c.status.cluster != cluster {
            let meta = &c.meta;
            return Err(anyhow!("container {}/{} reported for another cluster", meta.namespace, meta.name).into());
        }
        let exists = self.change(&c.meta, |stored: &mut v1::Container| {
            if stored.status.cluster != cluster || (stored.status == c.status && stored.revision == c.revision) {
                return false;
            }
            stored.status.clone_from(&c.status);
            stored.revision.clone_from(&c.revision);
            if !c.owner.is_empty() {
                stored.spec.clone_from(&c.spec);
                stored.owner.clone_from(&c.owner);
            }
            true
        });
        if !exists.await? && !c.owner.is_empty() {
            self.create_missing(v1::Container { meta: reported_meta(&c.meta).into(), ..c.clone() }).await?;
        }
        Ok(())
    }

    /// Removes a workload's container. Others stay until a user deletes them.
    async fn container_gone(&self, cluster: &str, meta: &v1::Meta) -> Result<()> {
        match self.table::<v1::Container>().find(&meta.namespace, &meta.name).await? {
            Some(c) if !c.owner.is_empty() && c.status.cluster == cluster => {
                self.discard(Kind::Containers, &meta.namespace, &meta.name).await
            }
            _ => Ok(()),
        }
    }

    /// Removes what a Manager's first full snapshot does not contain: workload
    /// containers, segments of its cluster and the paths it owns, whose node_a
    /// is in its cluster.
    pub(crate) async fn prune_cluster(&self, cluster: &str, items: &HashMap<String, Arc<v1::Resource>>) -> Result<()> {
        let gone = |kind: Kind, meta: &v1::Meta| !items.contains_key(&object_key(kind.table(), meta));
        let in_cluster = ListOptions::field("cluster", cluster);
        for c in self.store.list(Kind::Containers, &in_cluster).await? {
            if gone(Kind::Containers, c.meta()) {
                self.container_gone(cluster, c.meta()).await?;
            }
        }
        let mut stale = self.store.list(Kind::Segments, &in_cluster).await?;
        for node in self.store.list(Kind::Nodes, &in_cluster).await? {
            stale.extend(self.store.list(Kind::Paths, &ListOptions::field("node_a", &node.meta().name)).await?);
        }
        for object in stale {
            if gone(object.kind(), object.meta()) {
                self.discard(object.kind(), "", &object.meta().name).await?;
            }
        }
        Ok(())
    }

    /// Stores an event of a Manager, replacing an earlier one of its name.
    pub(crate) async fn store_event(&self, cluster: &str, event: v1::Event) -> Result<()> {
        let event = v1::Event { cluster: cluster.to_owned(), ..event };
        let exists = self.change(event.meta(), |stored: &mut v1::Event| {
            *stored = v1::Event { meta: stored.meta.clone(), ..event.clone() };
            true
        });
        if !exists.await? {
            let meta = v1::Meta { labels: Default::default(), ..reported_meta(&event.meta) };
            self.create_missing(v1::Event { meta: meta.into(), ..event }).await?;
        }
        Ok(())
    }
}
