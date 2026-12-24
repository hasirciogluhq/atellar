use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use atellar_api::v1::SubjectType;
use connectrpc::{ConnectError, RequestContext, RequestHead};
use http::header::AUTHORIZATION;

use crate::Error;

/// An authenticated caller.
#[derive(Clone, Debug, PartialEq)]
pub struct Principal {
    pub ty: SubjectType,
    /// User or automation name, cluster name (Manager), node name, or
    /// workload name.
    pub name: String,
    /// The cluster of a Manager, node or workload.
    pub cluster: String,
    /// The fixed scopes of admin, Manager, node and workload principals;
    /// users and automations (`None`) get theirs from role bindings.
    pub scopes: Option<&'static [&'static str]>,
    /// The hash of the API key used, for self-renewal.
    pub key_hash: Option<String>,
    /// When the credential used expires.
    pub expires: Option<SystemTime>,
}

/// Maps a bearer credential to a principal.
#[async_trait]
pub trait Authenticator: Send + Sync + 'static {
    async fn authenticate(&self, credential: &str) -> Result<Principal, Error>;
}

/// Authenticates every call except the public procedures (join calls that
/// carry their own token) before its body is read. Handlers get the caller
/// with [`principal`] and authorize it, since they know the namespace.
pub struct Interceptor<A> {
    authenticator: Arc<A>,
    public: &'static [&'static str],
}

impl<A: Authenticator> Interceptor<A> {
    /// `public` are paths like `/atellar.v1.HubService/RegisterManager`.
    pub fn new(authenticator: Arc<A>, public: &'static [&'static str]) -> Self {
        Self { authenticator, public }
    }
}

#[async_trait]
impl<A: Authenticator> connectrpc::Interceptor for Interceptor<A> {
    async fn intercept_head(&self, head: &mut RequestHead<'_>) -> Result<(), ConnectError> {
        if self.public.contains(&head.path()) {
            return Ok(());
        }
        let credential = head
            .header(AUTHORIZATION)
            .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "))
            .filter(|c| !c.is_empty())
            .ok_or_else(|| ConnectError::unauthenticated("missing bearer credential"))?;
        let principal = self.authenticator.authenticate(credential).await.map_err(|e| match e {
            Error::Invalid => ConnectError::unauthenticated(e.to_string()),
            Error::Backend(e) => ConnectError::unavailable(format!("{e:#}")),
        })?;
        head.extensions_mut().insert(Arc::new(principal));
        Ok(())
    }
}

/// The caller of a request; `None` for public procedures.
pub fn principal(ctx: &RequestContext) -> Option<&Arc<Principal>> {
    ctx.extensions().get()
}

#[cfg(test)]
mod tests {
    use connectrpc::{ErrorCode, Interceptor as _};
    use http::{Extensions, HeaderMap};

    use super::*;

    struct Keys;

    #[async_trait]
    impl Authenticator for Keys {
        async fn authenticate(&self, credential: &str) -> Result<Principal, Error> {
            match credential {
                "good" => Ok(Principal {
                    ty: SubjectType::User,
                    name: "ada".into(),
                    cluster: String::new(),
                    scopes: None,
                    key_hash: None,
                    expires: None,
                }),
                "down" => Err(Error::Backend(anyhow::anyhow!("no database"))),
                _ => Err(Error::Invalid),
            }
        }
    }

    #[tokio::test]
    async fn authenticates_all_but_public_procedures() {
        let interceptor = Interceptor::new(Arc::new(Keys), &["/s/Join"]);
        for (path, header, want) in [
            ("/s/Get", Some("Bearer good"), Ok(Some("ada"))),
            ("/s/Get", Some("Bearer bad"), Err(ErrorCode::Unauthenticated)),
            ("/s/Get", Some("Bearer down"), Err(ErrorCode::Unavailable)),
            ("/s/Get", Some("Bearer "), Err(ErrorCode::Unauthenticated)),
            ("/s/Get", Some("good"), Err(ErrorCode::Unauthenticated)),
            ("/s/Get", None, Err(ErrorCode::Unauthenticated)),
            ("/s/Join", None, Ok(None)),
        ] {
            let mut headers = HeaderMap::new();
            if let Some(h) = header {
                headers.insert(AUTHORIZATION, h.parse().unwrap());
            }
            let mut extensions = Extensions::new();
            let res = interceptor.intercept_head(&mut RequestHead::new(path, &headers, &mut extensions)).await;
            let ctx = RequestContext::new(headers).with_extensions(extensions);
            let got = res.map(|()| principal(&ctx).map(|p| p.name.as_str())).map_err(|e| e.code);
            assert_eq!(got, want, "{path} {header:?}");
        }
    }
}
