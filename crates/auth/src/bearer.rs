use std::fmt;
use std::sync::{Arc, RwLock};

use connectrpc::ConnectError;
use connectrpc::client::{BoxFuture, ClientBody, ClientTransport};
use http::header::AUTHORIZATION;
use http::{HeaderValue, Request, Response};

/// A credential shared by the clients that send it and the task that renews
/// it.
#[derive(Clone)]
pub struct Credential(Arc<RwLock<String>>);

impl Credential {
    pub fn new(secret: impl Into<String>) -> Self {
        Self(Arc::new(RwLock::new(secret.into())))
    }

    /// Replaces the credential for every later call of its clients.
    pub fn set(&self, secret: impl Into<String>) {
        *self.0.write().unwrap() = secret.into();
    }

    pub fn get(&self) -> String {
        self.0.read().unwrap().clone()
    }
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credential")
    }
}

/// A client transport that adds a credential to every call.
#[derive(Clone, Debug)]
pub struct Bearer<T> {
    transport: T,
    credential: Credential,
}

impl<T> Bearer<T> {
    pub fn new(transport: T, credential: Credential) -> Self {
        Self { transport, credential }
    }
}

impl<T: ClientTransport<Error = ConnectError>> ClientTransport for Bearer<T> {
    type ResponseBody = T::ResponseBody;
    type Error = ConnectError;

    fn send(
        &self,
        mut request: Request<ClientBody>,
    ) -> BoxFuture<'static, Result<Response<Self::ResponseBody>, Self::Error>> {
        match HeaderValue::try_from(format!("Bearer {}", self.credential.0.read().unwrap())) {
            Ok(mut value) => {
                value.set_sensitive(true);
                request.headers_mut().insert(AUTHORIZATION, value);
                self.transport.send(request)
            }
            Err(_) => Box::pin(async {
                Err(ConnectError::invalid_argument("the credential contains characters that cannot be sent"))
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use connectrpc::client::full_body;
    use http_body_util::Empty;

    use super::*;

    /// Answers with the `Authorization` header it got.
    #[derive(Clone)]
    struct Echo;

    impl ClientTransport for Echo {
        type ResponseBody = Empty<bytes::Bytes>;
        type Error = ConnectError;

        fn send(
            &self,
            req: Request<ClientBody>,
        ) -> BoxFuture<'static, Result<Response<Self::ResponseBody>, Self::Error>> {
            let mut res = Response::new(Empty::new());
            res.headers_mut().extend(req.headers().get(AUTHORIZATION).cloned().map(|v| (AUTHORIZATION, v)));
            Box::pin(async { Ok(res) })
        }
    }

    #[tokio::test]
    async fn sends_the_current_credential() {
        let credential = Credential::new("one");
        let transport = Bearer::new(Echo, credential.clone());
        for (secret, want) in [("one", Some("Bearer one")), ("two", Some("Bearer two")), ("bad\n", None)] {
            credential.set(secret);
            let res = transport.send(Request::new(full_body(bytes::Bytes::new()))).await;
            let got = res.ok().map(|r| r.headers()[AUTHORIZATION].to_str().unwrap().to_owned());
            assert_eq!(got.as_deref(), want);
        }
    }
}
