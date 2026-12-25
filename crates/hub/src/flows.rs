use atellar_api::v1;
use atellar_auth::Verb;
use atellar_store::flow_matches;
use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream};
use futures::stream::{select_all, try_unfold};
use futures::{Stream, StreamExt, TryStreamExt};

use crate::Hub;
use crate::peers::{forward, is_forwarded};

impl v1::FlowService for Hub {
    async fn list_flows(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::FlowsRequest>,
    ) -> ServiceResult<v1::ListFlowsResponse> {
        let req = request.to_owned_message();
        self.authorize(&ctx, "flows", Verb::Read, &req.namespace).await?;
        Response::ok(v1::ListFlowsResponse { items: self.store.list_flows(&req).await?, ..Default::default() })
    }

    async fn watch_flows(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::FlowsRequest>,
    ) -> ServiceResult<ServiceStream<v1::Flow>> {
        let req = request.to_owned_message();
        let revoked = self.revoked(&ctx).await?;
        self.authorize(&ctx, "flows", Verb::Read, &req.namespace).await?;
        let filter = req.clone();
        let local = self.flows.subscribe_filtered(move |f| flow_matches(f, &filter));
        let local = try_unfold(local, |mut flows| async {
            match flows.recv().await {
                Some(flow) => Ok(Some((flow, flows))),
                None => Err(ConnectError::unavailable("client too slow; watch again")),
            }
        });
        // The Hubs that are alive now; flows of Hubs started later are missing.
        let peers = if is_forwarded(&ctx) { Vec::new() } else { self.peers().await };
        let remote = peers.into_iter().map(|addr| self.clone().peer_flows(addr, &ctx, req.clone()).boxed());
        self.stream(select_all(remote.chain([local.boxed()])).take_until(revoked))
    }
}

impl Hub {
    /// The flows another Hub gets from its Managers, until it goes away.
    fn peer_flows(
        self,
        addr: String,
        ctx: &RequestContext,
        req: v1::FlowsRequest,
    ) -> impl Stream<Item = Result<v1::Flow, ConnectError>> + use<> {
        let options = forward(ctx);
        let hub = addr.clone();
        let flows = async move {
            let (transport, config) = self.connect(&addr)?;
            let flows = v1::FlowServiceClient::new(transport, config).watch_flows_with_options(req, options).await?;
            Ok::<_, ConnectError>(try_unfold(flows, |mut flows| async {
                let Some(flow) = flows.message().await? else { return Ok::<_, ConnectError>(None) };
                Ok(Some((flow.to_owned_message(), flows)))
            }))
        };
        futures::stream::once(flows).try_flatten().filter_map(move |flow| {
            if let Err(e) = &flow {
                tracing::warn!(hub, "watch flows: {e}");
            }
            std::future::ready(flow.ok().map(Ok))
        })
    }
}
