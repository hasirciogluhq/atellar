use atellar_api::ResourceKind;
use atellar_api::v1::{self, EventType};
use atellar_auth::Verb;
use atellar_store::{Event, Kind, watch};
use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream};

use super::custom_kinds::fill;
use crate::Hub;
use crate::access::{Access, caller};
use crate::api::{Api, options, target, valid_name};
use crate::template::{Template, apply, spec, table};

/// Stored as `<kind>/<name>`; only the API shows the name alone.
impl Api for v1::CustomObject {
    fn resource(name: &str) -> String {
        resource(name.split('/').next().unwrap_or_default())
    }

    fn valid_name(name: &str) -> Result<(), String> {
        let (kind, name) = name.split_once('/').ok_or("kind is required")?;
        valid_name(kind)?;
        valid_name(name)
    }

    async fn prepare(&mut self, hub: &Hub) -> Result<(), ConnectError> {
        self.random.clear();
        self.status = None.into();
        fill(&*hub.kind(&self.kind).await?, &mut self.spec).map_err(ConnectError::invalid_argument)
    }

    async fn update(&mut self, old: &Self, hub: &Hub) -> Result<(), ConnectError> {
        self.random.clone_from(&old.random);
        self.status.clone_from(&old.status);
        let kind = hub.kind(&self.kind).await?;
        // Its values stay in objects that were made before a field was removed.
        self.spec
            .retain(|name, value| old.spec.get(name) != Some(value) || kind.fields.iter().any(|f| f.name == *name));
        fill(&kind, &mut self.spec).map_err(ConnectError::invalid_argument)
    }

    /// Its values may decide what containers with the role of the template do,
    /// and whom an AccessGrant lets into the namespace.
    async fn authorize(&self, old: Option<&Self>, access: &Access, hub: &Hub) -> Result<(), ConnectError> {
        if old.is_some_and(|old| old.spec == self.spec) {
            return Ok(());
        }
        let kind = hub.kind(&self.kind).await?;
        for resource in Template::parse(&kind.template).and_then(|t| t.sample(&kind)).unwrap_or_default() {
            if let ResourceKind::AccessGrant(_) = resource {
                access.check(table(&resource), Verb::Write, &self.meta.namespace)?;
            }
            if let Some(spec) = spec(&resource) {
                hub.check_role(access, &self.meta.namespace, &spec.role).await?;
            }
        }
        Ok(())
    }

    fn view(&mut self, _: &Hub) {
        self.random.clear();
        let meta = self.meta.get_or_insert_default();
        if let Some((_, name)) = meta.name.split_once('/') {
            meta.name = name.to_owned();
        }
    }
}

/// What scopes name to allow access to the objects of a kind, or of all.
fn resource(kind: &str) -> String {
    if kind.is_empty() { "objects".to_owned() } else { format!("objects/{kind}") }
}

/// The object as it is stored.
fn stored(mut object: v1::CustomObject) -> v1::CustomObject {
    if let Some(meta) = object.meta.as_option_mut() {
        meta.name = format!("{}/{}", object.kind, meta.name);
    }
    object
}

impl Hub {
    async fn kind(&self, name: &str) -> Result<std::sync::Arc<v1::CustomKind>, ConnectError> {
        let kind = self.table().find("", name).await?;
        kind.ok_or_else(|| ConnectError::not_found(format!("there is no kind {name:?}")))
    }
}

impl v1::ObjectService for Hub {
    async fn list_objects(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::ListObjectsRequest>,
    ) -> ServiceResult<v1::ListObjectsResponse> {
        let req = request.to_owned_message();
        let mut opts = options(req.namespace, &req.label_selector)?;
        if !req.kind.is_empty() {
            self.kind(&req.kind).await?;
            opts = opts.and_field("kind", &req.kind);
        }
        let items = self.list_resource(&ctx, &resource(&req.kind), opts).await?;
        Response::ok(v1::ListObjectsResponse { items, ..Default::default() })
    }

    async fn get_object(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::ObjectRequest>,
    ) -> ServiceResult<v1::CustomObject> {
        let v1::ObjectRequest { kind, namespace, name, .. } = request.to_owned_message();
        let name = format!("{kind}/{name}");
        self.get_object(&ctx, v1::GetRequest { namespace, name, ..Default::default() }).await
    }

    async fn watch_objects(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::WatchObjectsRequest>,
    ) -> ServiceResult<ServiceStream<v1::ObjectEvent>> {
        let req = request.to_owned_message();
        let revoked = self.revoked(&ctx).await?;
        let readable = self.readable::<v1::CustomObject>(&ctx, &resource(&req.kind), &req.namespace).await?;
        self.kind(&req.kind).await?;
        let opts = options(req.namespace, &req.label_selector)?.and_field("kind", &req.kind);
        // Subscribed before the objects are listed, so no change is lost.
        let changes = self.store.subscribe();
        let events = watch(&self.store, Kind::Objects, opts.clone()).await?;
        let hub = self.clone();
        let prefix = format!("{}/", req.kind);
        let next = move |(mut events, mut changes): (tokio::sync::mpsc::Receiver<Event>, _)| {
            let (hub, prefix, opts) = (hub.clone(), prefix.clone(), opts.clone());
            async move {
                let event = loop {
                    tokio::select! {
                        event = events.recv() => break event?,
                        change = atellar_events::Subscription::<Event>::recv(&mut changes), if req.owned => {
                            let object = change?.object;
                            let owner = object.as_ref().map(|o| o.meta()).filter(|m| m.owner.starts_with(&prefix));
                            let Some(meta) = owner else { continue };
                            let Ok(owner) = hub.store.get(Kind::Objects, &meta.namespace, &meta.owner).await else {
                                continue;
                            };
                            if opts.matches(&owner) {
                                break Event { kind: Kind::Objects, ty: EventType::Modified, object: Some(owner) };
                            }
                        }
                    }
                };
                Some((event, (events, changes)))
            }
        };
        let events = futures::stream::unfold((events, changes), next);
        let hub = self.clone();
        let events = futures::StreamExt::filter_map(events, move |e| {
            let object = e.object.and_then(<v1::CustomObject as atellar_store::Object>::from_any);
            let visible = object.as_ref().is_none_or(|o| readable(&o.meta.namespace));
            let object = object.map(|o| hub.shown(o)).into();
            let event = v1::ObjectEvent { r#type: e.ty.into(), object, ..Default::default() };
            std::future::ready(visible.then_some(Ok(event)))
        });
        self.stream(futures::StreamExt::take_until(events, revoked))
    }

    async fn create_object(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::CreateObjectRequest>,
    ) -> ServiceResult<v1::CustomObject> {
        let request = request.to_owned_message();
        self.create_object(&ctx, request.object.into_option().map(stored), request.request_id).await
    }

    async fn update_object(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::CustomObject>,
    ) -> ServiceResult<v1::CustomObject> {
        self.update_object(&ctx, stored(request.to_owned_message())).await
    }

    async fn update_object_status(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::UpdateObjectStatusRequest>,
    ) -> ServiceResult<v1::CustomObject> {
        let v1::UpdateObjectStatusRequest { kind, namespace, name, status, .. } = request.to_owned_message();
        let name = format!("{kind}/{name}");
        self.write(&ctx, (namespace.clone(), name.clone()), |hub, caller| async move {
            hub.access(&caller).await?.check(&resource(&kind), Verb::Write, &namespace)?;
            let objects = hub.table::<v1::CustomObject>();
            let updated = objects.mutate(&namespace, &name, |o| {
                let changed = o.status != status;
                o.status.clone_from(&status);
                changed
            });
            Ok(hub.shown(updated.await?))
        })
        .await
    }

    async fn delete_object(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::ObjectRequest>,
    ) -> ServiceResult<v1::DeleteResponse> {
        let v1::ObjectRequest { kind, namespace, name, .. } = request.to_owned_message();
        let name = format!("{kind}/{name}");
        self.delete_object::<v1::CustomObject>(&ctx, v1::DeleteRequest { namespace, name, ..Default::default() }).await
    }

    async fn apply(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::ApplyRequest>,
    ) -> ServiceResult<v1::Resource> {
        let resource = request.to_owned_message().resource.into_option().and_then(|r| r.kind);
        let resource = resource.ok_or_else(|| ConnectError::invalid_argument("resource is required"))?;
        // Operators apply everything again and again; only changes and
        // refusals belong into the audit log.
        let access = self.access(&*caller(&ctx)?).await?;
        if let Ok((resource, false)) = apply(self, &access, &resource, false).await {
            return Response::ok(atellar_api::resource(resource));
        }
        let object = target(crate::template::meta(&resource));
        self.write(&ctx, object, |hub, caller| async move {
            let (resource, _) = apply(&hub, &hub.access(&caller).await?, &resource, true).await?;
            Ok(atellar_api::resource(resource))
        })
        .await
    }
}
