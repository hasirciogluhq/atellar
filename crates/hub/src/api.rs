//! The standard methods of every kind, served from the store. A kind
//! implements [`Api`] for its own rules and [`api!`] for its service.

use std::sync::Arc;

use atellar_api::v1;
use atellar_auth::{Principal, Verb};
use atellar_store::{Error, Kind, ListOptions, Object, parse_selector, watch};
use connectrpc::{ConnectError, RequestContext, Response, ServiceResult, ServiceStream};
use futures::{Stream, StreamExt};

use crate::Hub;
use crate::access::{Access, caller};

type Result<T = (), E = ConnectError> = std::result::Result<T, E>;

/// The ID of a create request among those of its caller: nobody gets what
/// somebody else created with the same ID.
pub(crate) fn own_request(caller: &Principal, id: &str) -> String {
    if id.is_empty() { String::new() } else { format!("{:?}/{}/{id}", caller.ty, caller.name) }
}

/// The rules of one kind.
pub(crate) trait Api: Object {
    /// What scopes name to allow access to the object.
    fn resource(_name: &str) -> String {
        Self::KIND.table().to_owned()
    }

    fn valid_name(name: &str) -> Result<(), String> {
        valid_name(name)
    }

    /// Validates and fills a new object. A retried request runs it again;
    /// whatever it allocates is then unused, because the store returns the
    /// first result.
    fn prepare(&mut self, _hub: &Hub) -> impl Future<Output = Result> + Send {
        async { Ok(()) }
    }

    /// Validates a requested update and takes over the fields of `old` that
    /// never change through it.
    fn update(&mut self, _old: &Self, _hub: &Hub) -> impl Future<Output = Result> + Send {
        async { Ok(()) }
    }

    /// The containers it runs, which must be admissible in its namespace.
    fn spec(&self) -> Option<&v1::ContainerSpec> {
        None
    }

    /// Checks what a caller who may write this kind needs besides that.
    fn authorize(&self, old: Option<&Self>, access: &Access, hub: &Hub) -> impl Future<Output = Result> + Send {
        async move {
            match self.spec() {
                Some(spec) if old.and_then(Api::spec) != Some(spec) => {
                    hub.check_spec(access, &self.meta().namespace, spec).await
                }
                _ => Ok(()),
            }
        }
    }

    /// Runs before a delete.
    fn remove(&self, _hub: &Hub) -> impl Future<Output = Result> + Send {
        async { Ok(()) }
    }

    /// Runs after the object was created, updated or deleted.
    fn written(&self, _hub: &Hub) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Changes a copy into what readers get.
    fn view(&mut self, _hub: &Hub) {}
}

/// Implements the service of a kind with the methods its protobuf service has,
/// plus any other methods given as they are.
macro_rules! api {
    ($service:ident for $kind:ident {
        list: $list:ident -> $items:ident,
        $(get: $get:ident,)?
        watch: $watch:ident -> $event:ident,
        $(create: $create:ident($create_request:ident.$field:ident),)?
        $(update: $update:ident,)?
        $(delete: $delete:ident,)?
        $(other: { $($other:tt)* })?
    }) => {
        impl v1::$service for $crate::Hub {
            async fn $list(
                &self,
                ctx: connectrpc::RequestContext,
                request: connectrpc::ServiceRequest<'_, v1::ListRequest>,
            ) -> connectrpc::ServiceResult<v1::$items> {
                let items = self.list_objects(&ctx, request.to_owned_message()).await?;
                connectrpc::Response::ok(v1::$items { items, ..Default::default() })
            }

            $(async fn $get(
                &self,
                ctx: connectrpc::RequestContext,
                request: connectrpc::ServiceRequest<'_, v1::GetRequest>,
            ) -> connectrpc::ServiceResult<v1::$kind> {
                self.get_object(&ctx, request.to_owned_message()).await
            })?

            async fn $watch(
                &self,
                ctx: connectrpc::RequestContext,
                request: connectrpc::ServiceRequest<'_, v1::WatchRequest>,
            ) -> connectrpc::ServiceResult<connectrpc::ServiceStream<v1::$event>> {
                self.watch_objects(&ctx, request.to_owned_message(), |ty, object| {
                    v1::$event { r#type: ty.into(), object: object.into(), ..Default::default() }
                })
                .await
            }

            $(async fn $create(
                &self,
                ctx: connectrpc::RequestContext,
                request: connectrpc::ServiceRequest<'_, v1::$create_request>,
            ) -> connectrpc::ServiceResult<v1::$kind> {
                let request = request.to_owned_message();
                self.create_object(&ctx, request.$field.into_option(), request.request_id).await
            })?

            $(async fn $update(
                &self,
                ctx: connectrpc::RequestContext,
                request: connectrpc::ServiceRequest<'_, v1::$kind>,
            ) -> connectrpc::ServiceResult<v1::$kind> {
                self.update_object(&ctx, request.to_owned_message()).await
            })?

            $(async fn $delete(
                &self,
                ctx: connectrpc::RequestContext,
                request: connectrpc::ServiceRequest<'_, v1::DeleteRequest>,
            ) -> connectrpc::ServiceResult<v1::DeleteResponse> {
                self.delete_object::<v1::$kind>(&ctx, request.to_owned_message()).await
            })?

            $($($other)*)?
        }
    };
}
pub(crate) use api;

/// The namespace that decides who may access an object: cluster-wide kinds
/// have none, whatever the caller sent.
fn scope<T: Object>(namespace: &str) -> &str {
    if T::KIND.namespaced() { namespace } else { "" }
}

impl Hub {
    pub(crate) async fn list_objects<T: Api>(&self, ctx: &RequestContext, req: v1::ListRequest) -> Result<Vec<T>> {
        self.list_resource(ctx, T::KIND.table(), options(req.namespace, &req.label_selector)?).await
    }

    /// Lists what the caller can read of `resource`.
    pub(crate) async fn list_resource<T: Api>(
        &self,
        ctx: &RequestContext,
        resource: &str,
        opts: ListOptions,
    ) -> Result<Vec<T>> {
        let readable = self.readable::<T>(ctx, resource, &opts.namespace).await?;
        let objects = self.table::<T>().list(&opts).await?;
        Ok(objects.into_iter().filter(|o| readable(&o.meta().namespace)).map(|o| self.shown(o)).collect())
    }

    pub(crate) async fn get_object<T: Api>(&self, ctx: &RequestContext, req: v1::GetRequest) -> ServiceResult<T> {
        self.authorize(ctx, &T::resource(&req.name), Verb::Read, scope::<T>(&req.namespace)).await?;
        Response::ok(self.shown(self.table::<T>().get(&req.namespace, &req.name).await?))
    }

    pub(crate) async fn watch_objects<T: Api, E: Send + 'static>(
        &self,
        ctx: &RequestContext,
        req: v1::WatchRequest,
        event: fn(v1::EventType, Option<T>) -> E,
    ) -> ServiceResult<ServiceStream<E>> {
        let revoked = self.revoked(ctx).await?;
        let readable = self.readable::<T>(ctx, T::KIND.table(), &req.namespace).await?;
        let events = watch(&self.store, T::KIND, options(req.namespace, &req.label_selector)?).await?;
        let hub = self.clone();
        let events = futures::stream::unfold(events, |mut events| async { Some((events.recv().await?, events)) });
        let events = events.filter_map(move |e| {
            let object = e.object.and_then(T::from_any);
            let visible = object.as_ref().is_none_or(|o| readable(&o.meta().namespace));
            std::future::ready(visible.then(|| Ok(event(e.ty, object.map(|o| hub.shown(o))))))
        });
        self.stream(events.take_until(revoked))
    }

    pub(crate) async fn create_object<T: Api>(
        &self,
        ctx: &RequestContext,
        object: Option<T>,
        request_id: String,
    ) -> ServiceResult<T> {
        let object = object.filter(|o| *o.meta() != v1::Meta::default());
        self.write(ctx, object.as_ref().map(|o| target(o.meta())).unwrap_or_default(), |hub, caller| async move {
            let mut object = object.ok_or_else(|| ConnectError::invalid_argument("meta is required"))?;
            hub.admit(&hub.access(&caller).await?, &mut object).await?;
            let created = hub.table().create(object, &own_request(&caller, &request_id)).await?;
            created.written(&hub).await;
            Ok(hub.shown(created))
        })
        .await
    }

    pub(crate) async fn update_object<T: Api>(&self, ctx: &RequestContext, object: T) -> ServiceResult<T> {
        self.write(ctx, target(object.meta()), |hub, caller| async move {
            let access = hub.access(&caller).await?;
            let meta = object.meta();
            check_write(&access, &object)?;
            let table = hub.table::<T>();
            let updated = loop {
                let old = table.get(&meta.namespace, &meta.name).await?;
                if meta.resource_version != 0 && meta.resource_version != old.meta().resource_version {
                    return Err(Error::Conflict.into());
                }
                let mut new = object.clone();
                hub.amend(&access, &mut new, &old).await?;
                match table.update(new).await {
                    // Without a version the update applies to whatever is stored.
                    Err(Error::Conflict) if meta.resource_version == 0 => {}
                    updated => break updated?,
                }
            };
            updated.written(&hub).await;
            Ok(hub.shown(updated))
        })
        .await
    }

    /// Checks and fills a new object.
    async fn admit<T: Api>(&self, access: &Access, object: &mut T) -> Result {
        check_write(access, object)?;
        let meta = object.meta();
        T::valid_name(&meta.name).map_err(ConnectError::invalid_argument)?;
        let namespace = &meta.namespace;
        if T::KIND.namespaced()
            && let Err(e) = self.store.get(Kind::Namespaces, "", namespace).await
        {
            return Err(ConnectError::failed_precondition(format!("namespace {namespace:?}: {e:#}")));
        }
        if !meta.owner.is_empty()
            && let Err(e) = self.table::<v1::CustomObject>().get(scope::<T>(namespace), &meta.owner).await
        {
            return Err(ConnectError::failed_precondition(format!("owner {:?}: {e:#}", meta.owner)));
        }
        object.prepare(self).await?;
        object.authorize(None, access, self).await
    }

    /// Checks and fills the new form of the stored object `old`.
    async fn amend<T: Api>(&self, access: &Access, object: &mut T, old: &T) -> Result {
        check_write(access, object)?;
        object.meta_mut().owner.clone_from(&old.meta().owner);
        object.update(old, self).await?;
        object.meta_mut().resource_version = old.meta().resource_version;
        object.authorize(Some(old), access, self).await
    }

    /// Makes an owned object what `object` says and returns it with whether
    /// that changes anything; without `write` it only finds that out.
    pub(crate) async fn apply<T: Api>(&self, access: &Access, object: &T, write: bool) -> Result<(T, bool)> {
        let table = self.table::<T>();
        let meta = object.meta();
        loop {
            let mut new = object.clone();
            check_write(access, &new)?;
            let stored = match table.find(&meta.namespace, &meta.name).await? {
                None => {
                    self.admit(access, &mut new).await?;
                    if !write {
                        return Ok((new, true));
                    }
                    table.create(new, "").await
                }
                Some(old) if old.meta().owner != meta.owner => {
                    let (kind, name) = (T::KIND.table(), &meta.name);
                    let message = format!("{kind} {name:?} exists and does not belong to {:?}", meta.owner);
                    return Err(ConnectError::already_exists(message));
                }
                Some(old) => {
                    let (labels, annotations) = (meta.labels.clone(), meta.annotations.clone());
                    *new.meta_mut() = v1::Meta { labels, annotations, ..old.meta().clone() };
                    self.amend(access, &mut new, &old).await?;
                    if new == *old || !write {
                        return Ok((self.shown(old.clone()), new != *old));
                    }
                    table.update(new).await
                }
            };
            match stored {
                // Somebody else was faster; look again.
                Err(Error::Exists | Error::Conflict) => {}
                stored => {
                    let stored = stored?;
                    stored.written(self).await;
                    return Ok((self.shown(stored), true));
                }
            }
        }
    }

    /// Refuses containers with rights the caller does not have, and with public
    /// ports that their namespace may not open.
    pub(crate) async fn check_spec(&self, access: &Access, namespace: &str, spec: &v1::ContainerSpec) -> Result {
        if !spec.public_ports.is_empty() {
            let ns = self.table::<v1::Namespace>().get("", namespace).await?;
            if let Some(port) = spec.public_ports.iter().find(|p| !ns.may_open(p)) {
                return Err(ConnectError::permission_denied(format!(
                    "namespace {namespace} may not open public port {port}: an administrator allows ports with \
                     `atellar namespaces allow-ports`"
                )));
            }
        }
        self.check_role(access, namespace, &spec.role).await
    }

    /// Refuses to hand out a role with rights the caller does not have.
    pub(crate) async fn check_role(&self, access: &Access, namespace: &str, role: &str) -> Result {
        if role.is_empty() {
            return Ok(());
        }
        let Some(role) = self.table::<v1::Role>().find("", role).await? else {
            return Err(ConnectError::invalid_argument(format!("there is no role {role:?}")));
        };
        access.check_covers(&role, namespace)
    }

    pub(crate) async fn delete_object<T: Api>(
        &self,
        ctx: &RequestContext,
        req: v1::DeleteRequest,
    ) -> ServiceResult<v1::DeleteResponse> {
        self.write(ctx, (req.namespace.clone(), req.name.clone()), |hub, caller| async move {
            let access = hub.access(&caller).await?;
            access.check(&T::resource(&req.name), Verb::Write, scope::<T>(&req.namespace))?;
            let table = hub.table::<T>();
            table.get(&req.namespace, &req.name).await?.remove(&hub).await?;
            table.delete(&req.namespace, &req.name).await?.written(&hub).await;
            Ok(v1::DeleteResponse::default())
        })
        .await
    }

    /// Which namespaces a list or watch may show: the requested one, or
    /// without one every namespace the caller can read.
    pub(crate) async fn readable<T: Api>(
        &self,
        ctx: &RequestContext,
        resource: &str,
        namespace: &str,
    ) -> Result<impl Fn(&str) -> bool + Send + 'static + use<T>> {
        let access = self.access(&*caller(ctx)?).await?;
        if !namespace.is_empty() || !T::KIND.namespaced() {
            access.check(resource, Verb::Read, scope::<T>(namespace))?;
        }
        let resource = resource.to_owned();
        Ok(move |namespace: &str| access.allows(&resource, Verb::Read, namespace))
    }

    pub(crate) fn shown<T: Api>(&self, object: Arc<T>) -> T {
        let mut object = Arc::unwrap_or_clone(object);
        object.view(self);
        object
    }

    /// Answers with a stream that ends when the Hub shuts down.
    pub(crate) fn stream<T: Send + 'static>(
        &self,
        items: impl Stream<Item = Result<T>> + Send + 'static,
    ) -> ServiceResult<ServiceStream<T>> {
        Response::stream_ok(items.take_until(self.shutdown.clone().cancelled_owned()))
    }
}

fn check_write<T: Api>(access: &Access, object: &T) -> Result {
    let meta = object.meta();
    access.check(&T::resource(&meta.name), Verb::Write, scope::<T>(&meta.namespace))
}

/// The namespace and name the audit log records.
pub(crate) fn target(meta: &v1::Meta) -> (String, String) {
    (meta.namespace.clone(), meta.name.clone())
}

pub(crate) fn options(namespace: String, selector: &str) -> Result<ListOptions> {
    let selector = parse_selector(selector).map_err(ConnectError::invalid_argument)?;
    Ok(ListOptions { namespace, selector, ..Default::default() })
}

/// Accepts DNS labels, so every name works in DNS and as part of an ID.
pub(crate) fn valid_name(name: &str) -> Result<(), String> {
    let allowed = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-';
    if (1..=63).contains(&name.len()) && name.bytes().all(allowed) && !name.starts_with('-') && !name.ends_with('-') {
        return Ok(());
    }
    Err(format!("invalid name {name:?}: lowercase letters, digits and '-', at most 63 characters"))
}
