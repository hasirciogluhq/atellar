use atellar_api::v1;
use atellar_auth::{Action, allows, principal, workload_scopes};
use atellar_pki::{Identity, Kind};
use connectrpc::{ConnectError, InboundStream, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream};

use crate::Hub;

/// The cluster of the calling Manager.
fn manager(ctx: &RequestContext) -> Result<String, ConnectError> {
    let manager = principal(ctx).filter(|p| allows(p.scopes.unwrap_or_default(), Action::ManagerSync));
    manager.map(|p| p.cluster.clone()).ok_or_else(|| ConnectError::permission_denied("only Managers may call this"))
}

/// Called by Managers.
impl v1::HubService for Hub {
    async fn register_manager(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, v1::RegisterManagerRequest>,
    ) -> ServiceResult<v1::RegisterManagerResponse> {
        Response::ok(self.admit_manager(request.to_owned_message()).await?)
    }

    async fn register_node(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::RegisterNodeRequest>,
    ) -> ServiceResult<v1::RegisterNodeResponse> {
        Response::ok(self.admit_node(manager(&ctx)?, request.to_owned_message()).await?)
    }

    async fn renew_node(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::RenewNodeRequest>,
    ) -> ServiceResult<v1::RenewNodeResponse> {
        Response::ok(self.renew_node_credentials(&manager(&ctx)?, request.to_owned_message()).await?)
    }

    async fn allocate_block(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::AllocateBlockRequest>,
    ) -> ServiceResult<v1::IPBlock> {
        Response::ok(self.new_block(&manager(&ctx)?, request.to_owned_message()).await?)
    }

    async fn issue_certificate(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::IssueCertificateRequest>,
    ) -> ServiceResult<v1::IssueCertificateResponse> {
        let cluster = manager(&ctx)?;
        let req = request.to_owned_message();
        let identity = match req.workload.as_str() {
            "" => Identity::new(Kind::Manager, cluster, "manager"),
            workload if workload_scopes(workload).is_some() => Identity::new(Kind::Workload, cluster, workload),
            workload => return Err(ConnectError::invalid_argument(format!("unknown workload {workload:?}"))),
        };
        let cert_pem = self.sign_csr(&req.csr_pem, &identity)?;
        Response::ok(v1::IssueCertificateResponse { cert_pem, ..Default::default() })
    }

    async fn acquire_acme_lease(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::AcquireAcmeLeaseRequest>,
    ) -> ServiceResult<v1::AcquireAcmeLeaseResponse> {
        let granted = self.acme_lease(&manager(&ctx)?, request.to_owned_message()).await?;
        Response::ok(v1::AcquireAcmeLeaseResponse { granted, ..Default::default() })
    }

    async fn put_acme_challenge(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::AcmeChallenge>,
    ) -> ServiceResult<v1::PutAcmeChallengeResponse> {
        manager(&ctx)?;
        self.store_challenge(request.to_owned_message()).await?;
        Response::ok(v1::PutAcmeChallengeResponse::default())
    }

    async fn delete_acme_challenge(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::DeleteAcmeChallengeRequest>,
    ) -> ServiceResult<v1::DeleteAcmeChallengeResponse> {
        manager(&ctx)?;
        self.delete_challenge(request.token).await?;
        Response::ok(v1::DeleteAcmeChallengeResponse::default())
    }

    async fn put_certificate(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::Certificate>,
    ) -> ServiceResult<v1::PutCertificateResponse> {
        manager(&ctx)?;
        self.store_certificate(request.to_owned_message()).await?;
        Response::ok(v1::PutCertificateResponse::default())
    }

    async fn sync(
        &self,
        ctx: RequestContext,
        requests: InboundStream<v1::ManagerMessage>,
    ) -> ServiceResult<ServiceStream<v1::HubUpdate>> {
        self.sync_manager(manager(&ctx)?, requests).await
    }

    async fn relay(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, v1::RelayRequest>,
    ) -> ServiceResult<v1::RelayResponse> {
        if !self.is_hub(&ctx) {
            return Err(ConnectError::permission_denied("only Hubs may relay"));
        }
        let req = request.to_owned_message();
        let delivered = self.send_to_manager(&req.cluster, req.update.into_option().unwrap_or_default());
        Response::ok(v1::RelayResponse { delivered, ..Default::default() })
    }
}
