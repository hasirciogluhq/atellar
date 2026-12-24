//! The standard methods of every kind, served from the store. A kind
//! implements [`Api`] for its own rules and [`api!`] for its service.

use std::sync::Arc;

use atellar_api::v1;
use atellar_auth::Verb;
use atellar_store::{Error, Kind, ListOptions, Object, parse_selector, watch};
use connectrpc::{ConnectError, RequestContext, Response, ServiceResult, ServiceStream};
use futures::{Stream, StreamExt};

use crate::Hub;
use crate::access::caller;

type Result<T = (), E = ConnectError> = std::result::Result<T, E>;

/// The rules of one kind.
pub(crate) trait Api: Object {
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

    /// Runs before a delete.
    fn remove(&self, _hub: &Hub) -> impl Future<Output = Result> + Send {
        async { Ok(()) }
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
        let readable = self.readable::<T>(ctx, &req.namespace).await?;
        let opts = options(req.namespace, &req.label_selector)?;
        let objects = self.table::<T>().list(&opts).await?;
        Ok(objects.into_iter().filter(|o| readable(&o.meta().namespace)).map(|o| self.shown(o)).collect())
    }

    pub(crate) async fn get_object<T: Api>(&self, ctx: &RequestContext, req: v1::GetRequest) -> ServiceResult<T> {
        self.authorize(ctx, T::KIND.table(), Verb::Read, scope::<T>(&req.namespace)).await?;
        Response::ok(self.shown(self.table::<T>().get(&req.namespace, &req.name).await?))
    }

    pub(crate) async fn watch_objects<T: Api, E: Send + 'static>(
        &self,
        ctx: &RequestContext,
        req: v1::WatchRequest,
        event: fn(v1::EventType, Option<T>) -> E,
    ) -> ServiceResult<ServiceStream<E>> {
        let readable = self.readable::<T>(ctx, &req.namespace).await?;
        let events = watch(&self.store, T::KIND, options(req.namespace, &req.label_selector)?).await?;
        let hub = self.clone();
        let events = futures::stream::unfold(events, |mut events| async { Some((events.recv().await?, events)) });
        self.stream(events.filter_map(move |e| {
            let object = e.object.and_then(T::from_any);
            let visible = object.as_ref().is_none_or(|o| readable(&o.meta().namespace));
            std::future::ready(visible.then(|| Ok(event(e.ty, object.map(|o| hub.shown(o))))))
        }))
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
            let meta = object.meta();
            let access = hub.access(&caller).await?;
            access.check(T::KIND.table(), Verb::Write, scope::<T>(&meta.namespace))?;
            valid_name(&meta.name).map_err(ConnectError::invalid_argument)?;
            if T::KIND.namespaced()
                && let Err(e) = hub.store.get(Kind::Namespaces, "", &meta.namespace).await
            {
                let namespace = &meta.namespace;
                return Err(ConnectError::failed_precondition(format!("namespace {namespace:?}: {e:#}")));
            }
            object.prepare(&hub).await?;
            Ok(hub.shown(hub.table().create(object, &request_id).await?))
        })
        .await
    }

    pub(crate) async fn update_object<T: Api>(&self, ctx: &RequestContext, mut object: T) -> ServiceResult<T> {
        self.write(ctx, target(object.meta()), |hub, caller| async move {
            let meta = object.meta();
            let access = hub.access(&caller).await?;
            access.check(T::KIND.table(), Verb::Write, scope::<T>(&meta.namespace))?;
            let old = hub.table::<T>().get(&meta.namespace, &meta.name).await?;
            let version = old.meta().resource_version;
            if meta.resource_version != 0 && meta.resource_version != version {
                return Err(Error::Conflict.into());
            }
            object.update(&old, &hub).await?;
            object.meta_mut().resource_version = version;
            Ok(hub.shown(hub.table().update(object).await?))
        })
        .await
    }

    pub(crate) async fn delete_object<T: Api>(
        &self,
        ctx: &RequestContext,
        req: v1::DeleteRequest,
    ) -> ServiceResult<v1::DeleteResponse> {
        self.write(ctx, (req.namespace.clone(), req.name.clone()), |hub, caller| async move {
            let access = hub.access(&caller).await?;
            access.check(T::KIND.table(), Verb::Write, scope::<T>(&req.namespace))?;
            let table = hub.table::<T>();
            table.get(&req.namespace, &req.name).await?.remove(&hub).await?;
            table.delete(&req.namespace, &req.name).await?;
            Ok(v1::DeleteResponse::default())
        })
        .await
    }

    /// Which namespaces a list or watch may show: the requested one, or
    /// without one every namespace the caller can read.
    async fn readable<T: Api>(
        &self,
        ctx: &RequestContext,
        namespace: &str,
    ) -> Result<impl Fn(&str) -> bool + Send + 'static + use<T>> {
        let access = self.access(&*caller(ctx)?).await?;
        if !namespace.is_empty() || !T::KIND.namespaced() {
            access.check(T::KIND.table(), Verb::Read, scope::<T>(namespace))?;
        }
        Ok(move |namespace: &str| access.allows(T::KIND.table(), Verb::Read, namespace))
    }

    fn shown<T: Api>(&self, object: Arc<T>) -> T {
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

/// The namespace and name the audit log records.
fn target(meta: &v1::Meta) -> (String, String) {
    (meta.namespace.clone(), meta.name.clone())
}

fn options(namespace: String, selector: &str) -> Result<ListOptions> {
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
