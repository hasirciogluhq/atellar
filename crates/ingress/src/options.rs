//! What an Ingress says about all its routes.

use std::net::IpAddr;
use std::sync::Arc;

use atellar_api::EnumValue;
use atellar_api::v1::{self, BackendProtocol};
use http::{HeaderMap, HeaderName, HeaderValue};
use ipnet::IpNet;

use crate::metrics::Stats;
use crate::rate_limit::RateLimiter;
use crate::upstream::{Tls, Upstream};

/// The options of one Ingress and what is counted for it. Its counters and
/// limits go on when the options change.
#[derive(Debug)]
pub struct Options {
    /// `namespace/name`.
    pub name: String,
    pub stats: Arc<Stats>,
    allow: Vec<IpNet>,
    pub limiter: Option<Arc<RateLimiter>>,
    pub max_body: Option<u64>,
    pub plain_http: bool,
    pub strip_prefix: bool,
    pub sticky: bool,
    pub access_log: bool,
    pub request_headers: Headers,
    pub response_headers: Headers,
    backend_protocol: EnumValue<BackendProtocol>,
    /// For HTTPS backends; `None` when their certificates cannot be verified.
    tls: Option<Arc<Tls>>,
}

impl Options {
    pub fn new(name: &str, i: &v1::Ingress, backend_ca_pem: &str, previous: Option<&Self>) -> Self {
        let limiter = i.rate_limit.as_option().map(|limit| {
            let old = previous.and_then(|p| p.limiter.clone()).filter(|l| l.is(limit));
            old.unwrap_or_else(|| Arc::new(RateLimiter::new(limit)))
        });
        let tls = (i.backend_protocol == BackendProtocol::Https).then(|| {
            let ca_pem = (!i.backend_skip_verify).then_some(backend_ca_pem);
            // Open connections stay usable while the CA is the same.
            match previous.and_then(|p| p.tls.clone()).filter(|t| t.trusts(ca_pem)) {
                Some(tls) => Ok(tls),
                None => Tls::new(ca_pem).map(Arc::new),
            }
        });
        let tls = tls.transpose().unwrap_or_else(|e| {
            tracing::warn!(ingress = name, "ingress: CA of the backends: {e:#}");
            None
        });
        Self {
            name: name.to_owned(),
            stats: previous.map(|p| p.stats.clone()).unwrap_or_default(),
            allow: i.allow_cidrs.iter().filter_map(|c| c.parse().ok()).collect(),
            limiter,
            max_body: u64::try_from(i.max_body_bytes).ok().filter(|max| *max != 0),
            plain_http: i.no_https_redirect,
            strip_prefix: i.strip_prefix,
            sticky: i.sticky,
            access_log: i.access_log,
            request_headers: Headers::new(&i.request_headers),
            response_headers: Headers::new(&i.response_headers),
            backend_protocol: i.backend_protocol,
            tls,
        }
    }

    pub fn allows(&self, client: IpAddr) -> bool {
        self.allow.is_empty() || self.allow.iter().any(|net| net.contains(&client))
    }

    /// How to talk to backends whose certificate names `backend_name`; `None`
    /// when it cannot be verified.
    pub fn upstream(&self, backend_name: &str) -> Option<Upstream> {
        if self.backend_protocol == BackendProtocol::Https {
            Some(Upstream::Https(self.tls.clone()?, backend_name.to_owned()))
        } else if self.backend_protocol == BackendProtocol::H2c {
            Some(Upstream::H2c)
        } else {
            Some(Upstream::Http1)
        }
    }
}

/// Changes to the headers of a message.
#[derive(Debug, Default, PartialEq)]
pub struct Headers {
    set: Vec<(HeaderName, HeaderValue)>,
    remove: Vec<HeaderName>,
}

impl Headers {
    fn new(changes: &v1::HeaderChanges) -> Self {
        Self {
            set: changes.set.iter().filter_map(|(k, v)| Some((k.parse().ok()?, v.parse().ok()?))).collect(),
            remove: changes.remove.iter().filter_map(|name| name.parse().ok()).collect(),
        }
    }

    pub fn apply(&self, headers: &mut HeaderMap) {
        for name in &self.remove {
            headers.remove(name);
        }
        for (name, value) in &self.set {
            headers.insert(name, value.clone());
        }
    }
}
