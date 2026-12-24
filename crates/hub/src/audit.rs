use std::time::SystemTime;

use atellar_api::{enum_name, timestamp, v1};
use atellar_auth::{Principal, Verb};
use atellar_store::new_id;
use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};

use crate::Hub;
use crate::access::caller;

impl Hub {
    /// Runs a write on `object` (namespace and name) and records it in the
    /// audit log. Both finish even if the caller hangs up.
    pub(crate) async fn write<T, F>(
        &self,
        ctx: &RequestContext,
        (namespace, name): (String, String),
        write: impl FnOnce(Hub, std::sync::Arc<Principal>) -> F,
    ) -> ServiceResult<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, ConnectError>> + Send + 'static,
    {
        let hub = self.clone();
        let caller = caller(ctx)?;
        let mut entry = v1::AuditEntry {
            id: new_id("aud"),
            time: timestamp(SystemTime::now()).into(),
            subject: v1::SubjectRef {
                r#type: enum_name(caller.ty.into()),
                name: caller.name.clone(),
                ..Default::default()
            }
            .into(),
            action: ctx.path().unwrap_or_default().to_owned(),
            namespace,
            name,
            ..Default::default()
        };
        let write = write(self.clone(), caller);
        let audited = async move {
            let result = write.await;
            entry.result = result.as_ref().map_or_else(|e| e.code.as_str(), |_| "ok").to_owned();
            if let Err(e) = hub.store.append_audit(entry).await {
                tracing::error!("audit: {e:#}");
            }
            result
        };
        let result = self.tasks.spawn(audited).await;
        Response::ok(result.map_err(|e| ConnectError::internal(e.to_string()))??)
    }
}

impl v1::AuditService for Hub {
    async fn list_audit(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::ListAuditRequest>,
    ) -> ServiceResult<v1::ListAuditResponse> {
        let req = request.to_owned_message();
        self.authorize(&ctx, "audit", Verb::Read, "").await?;
        let items = self.store.list_audit(&req.subject, req.limit.max(0) as usize).await?;
        Response::ok(v1::ListAuditResponse { items, ..Default::default() })
    }
}
