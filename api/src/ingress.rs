use std::borrow::Cow;
use std::slice;

use crate::v1::{Ingress, IngressProtocol, IngressRule};

impl Ingress {
    /// The class of the built-in ingress, which also serves Ingresses without
    /// one.
    pub const BUILT_IN: &str = "atellar";

    /// Its class, the built-in one if it names none.
    pub fn class_name(&self) -> &str {
        if self.class.is_empty() { Self::BUILT_IN } else { &self.class }
    }

    pub fn is_built_in(&self) -> bool {
        self.class_name() == Self::BUILT_IN
    }

    /// Whether its TLS connections end at the ingress, so that it sees
    /// requests.
    pub fn terminates_tls(&self) -> bool {
        self.protocol != IngressProtocol::Tcp && !self.tls_passthrough
    }

    /// Its host names in either form; none for TCP.
    pub fn all_hosts(&self) -> &[String] {
        match (&*self.hosts, &*self.host) {
            ([], "") => &[],
            ([], _) => slice::from_ref(&self.host),
            (hosts, _) => hosts,
        }
    }

    /// Its routes in either form.
    pub fn all_rules(&self) -> Cow<'_, [IngressRule]> {
        if !self.rules.is_empty() {
            return Cow::Borrowed(&self.rules);
        }
        Cow::Owned(vec![IngressRule {
            path: self.path.clone(),
            port: self.port,
            service: self.service.clone(),
            service_port: self.service_port,
            ..Default::default()
        }])
    }
}
