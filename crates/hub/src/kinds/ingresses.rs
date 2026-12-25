use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Context, anyhow};
use atellar_api::enum_name;
use atellar_api::v1::{self, BackendProtocol, IngressProtocol};
use atellar_auth::{SYSTEM_NAMESPACE, Verb};
use atellar_store::{Error, ListOptions};
use connectrpc::ConnectError;
use http::{HeaderName, HeaderValue};
use ipnet::IpNet;

use crate::Hub;
use crate::access::Access;
use crate::acme::{certificate_name, check_certificate};
use crate::api::{Api, api, valid_name};

impl Api for v1::Ingress {
    async fn prepare(&mut self, hub: &Hub) -> Result<(), ConnectError> {
        validate(self)?;
        hub.check_unused(self).await?;
        self.status = hub.certificate_status(self).await?.into();
        Ok(())
    }

    async fn update(&mut self, _: &Self, hub: &Hub) -> Result<(), ConnectError> {
        self.prepare(hub).await
    }

    /// A host belongs to the namespace that used it first, a wildcard with all
    /// hosts under it. Others could take over its traffic with a longer path or
    /// a more specific host.
    async fn authorize(&self, old: Option<&Self>, access: &Access, hub: &Hub) -> Result<(), ConnectError> {
        let had = old.map_or(&[][..], |old| old.all_hosts());
        let new: Vec<_> = self.all_hosts().iter().filter(|h| !had.contains(h)).collect();
        if new.is_empty() {
            return Ok(());
        }
        for other in hub.table::<v1::Ingress>().list(&ListOptions::default()).await? {
            let namespace = &other.meta.namespace;
            let same_class = other.class_name() == self.class_name();
            if !same_class || *namespace == self.meta.namespace || access.allows("ingresses", Verb::Write, namespace) {
                continue;
            }
            if let Some(host) = new.iter().find(|host| other.all_hosts().iter().any(|h| covers(h, host))) {
                let message = format!("host {host} belongs to namespace {namespace}");
                return Err(ConnectError::permission_denied(message));
            }
        }
        Ok(())
    }
}

/// Whether `pattern` is the host or a wildcard that matches it.
fn covers(pattern: &str, host: &str) -> bool {
    let parent = host.split_once('.').map(|(_, parent)| parent);
    pattern == host || pattern.strip_prefix("*.").is_some_and(|domain| Some(domain) == parent)
}

/// The headers the ingress sets itself for each connection and message.
const RESERVED_HEADERS: [&str; 9] = [
    "connection",
    "content-length",
    "host",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn validate(ingress: &mut v1::Ingress) -> Result<(), ConnectError> {
    if ingress.protocol == IngressProtocol::Unspecified {
        ingress.protocol = IngressProtocol::Http.into();
    }
    let short =
        !ingress.path.is_empty() || ingress.port != 0 || !ingress.service.is_empty() || ingress.service_port != 0;
    let checked = if !ingress.rules.is_empty() && short {
        Err("use either rules, or path, port, service and service_port".into())
    } else if !ingress.hosts.is_empty() && !ingress.host.is_empty() {
        Err("use either host or hosts".into())
    } else {
        normalize(ingress);
        check_routes(ingress).and_then(|()| check_hosts(ingress)).and_then(|()| check_options(ingress))
    };
    checked.map_err(ConnectError::invalid_argument)
}

/// Fills in the default path. The form with one route also drops what its
/// protocol has no use for.
fn normalize(ingress: &mut v1::Ingress) {
    let http = ingress.protocol == IngressProtocol::Http;
    if http {
        let one = ingress.rules.is_empty().then_some(&mut ingress.path);
        for path in one.into_iter().chain(ingress.rules.iter_mut().map(|r| &mut r.path)).filter(|p| p.is_empty()) {
            path.push('/');
        }
    } else {
        ingress.host.clear();
    }
    if ingress.rules.is_empty() {
        if http { ingress.port = 0 } else { ingress.path.clear() }
    }
}

fn check_routes(ingress: &v1::Ingress) -> Result<(), String> {
    let mut used = HashSet::new();
    for rule in &*ingress.all_rules() {
        if rule.service.is_empty() || !(1..=65535).contains(&rule.service_port) {
            return Err("service and service_port are required".into());
        }
        if rule.timeout_seconds < 0 {
            return Err("timeout_seconds must not be negative".into());
        }
        let (path, port) = (&rule.path, rule.port);
        if ingress.protocol == IngressProtocol::Http {
            if !path.starts_with('/') {
                return Err("path must start with /".into());
            }
            if port != 0 {
                return Err(format!("port {port} needs protocol tcp"));
            }
        } else {
            if !path.is_empty() {
                return Err(format!("path {path} needs protocol http"));
            }
            if !(1..=65535).contains(&port) || port == 80 || port == 443 {
                return Err(format!("tcp port {port} is out of range or reserved for HTTP(S)"));
            }
        }
        if !used.insert((path.clone(), port)) {
            return Err(format!("{} has two rules", target("", path, port)));
        }
    }
    Ok(())
}

fn check_hosts(ingress: &v1::Ingress) -> Result<(), String> {
    let hosts = ingress.all_hosts();
    if ingress.protocol != IngressProtocol::Http {
        return if hosts.is_empty() { Ok(()) } else { Err("hosts need protocol http".into()) };
    }
    if hosts.is_empty() {
        return Err("host \"\" is not a valid DNS name".into());
    }
    let mut used = HashSet::new();
    for host in hosts {
        let wildcard = host.strip_prefix("*.");
        if !valid_host(wildcard.unwrap_or(host)) {
            return Err(format!("host {host:?} is not a valid DNS name"));
        }
        // A controller of another class may get certificates in its own way.
        let certified = !ingress.tls_secret.is_empty() || ingress.tls_passthrough || !ingress.is_built_in();
        if wildcard.is_some() && !certified {
            return Err(format!("wildcard host {host:?} needs tls_secret or tls_passthrough"));
        }
        if !used.insert(host) {
            return Err(format!("host {host:?} is given twice"));
        }
    }
    Ok(())
}

fn check_options(ingress: &v1::Ingress) -> Result<(), String> {
    let i = ingress;
    if i.tls_passthrough {
        if i.protocol != IngressProtocol::Http {
            return Err("tls_passthrough needs protocol http".into());
        }
        if !matches!(&*i.all_rules(), [rule] if rule.path == "/") {
            return Err("tls_passthrough passes whole connections on: it takes one rule without a path".into());
        }
    }
    // What needs to see requests.
    let needing_requests = [
        ("tls_secret", !i.tls_secret.is_empty()),
        ("no_https_redirect", i.no_https_redirect),
        ("strip_prefix", i.strip_prefix),
        ("request_headers", i.request_headers.is_set()),
        ("response_headers", i.response_headers.is_set()),
        ("backend_protocol", i.backend_protocol != BackendProtocol::Unspecified),
        ("rate_limit", i.rate_limit.is_set()),
        ("max_body_bytes", i.max_body_bytes != 0),
        ("sticky", i.sticky),
        ("access_log", i.access_log),
    ];
    if !i.terminates_tls()
        && let Some((name, _)) = needing_requests.iter().find(|(_, set)| *set)
    {
        let mode = if i.tls_passthrough { "tls_passthrough" } else { "protocol tcp" };
        return Err(format!("{name} cannot be used with {mode}"));
    }
    let verification = [!i.backend_ca.is_empty(), i.backend_skip_verify].into_iter().filter(|set| *set).count();
    match (i.backend_protocol == BackendProtocol::Https, verification) {
        (true, 1) | (false, 0) => {}
        (true, _) => return Err("backend_protocol https needs either backend_ca or backend_skip_verify".into()),
        (false, _) => return Err("backend_ca and backend_skip_verify need backend_protocol https".into()),
    }
    for name in [&i.class, &i.tls_secret, &i.backend_ca].into_iter().filter(|n| !n.is_empty()) {
        valid_name(name)?;
    }
    if let Some(cidr) = i.allow_cidrs.iter().find(|c| c.parse::<IpNet>().is_err()) {
        return Err(format!("allow_cidrs: {cidr:?} is not a CIDR such as 192.0.2.0/24"));
    }
    if i.rate_limit.as_option().is_some_and(|l| l.requests < 1 || l.seconds < 0) {
        return Err("rate_limit needs a positive number of requests and seconds".into());
    }
    if i.max_body_bytes < 0 {
        return Err("max_body_bytes must not be negative".into());
    }
    check_headers(&i.request_headers)?;
    check_headers(&i.response_headers)
}

fn check_headers(changes: &v1::HeaderChanges) -> Result<(), String> {
    let mut used = HashSet::new();
    for name in changes.set.keys().chain(&changes.remove) {
        let parsed: HeaderName = name.parse().map_err(|_| format!("{name:?} is not a header name"))?;
        if RESERVED_HEADERS.contains(&parsed.as_str()) {
            return Err(format!("header {name} is set by the ingress"));
        }
        if !used.insert(parsed) {
            return Err(format!("header {name} is changed twice"));
        }
    }
    match changes.set.iter().find(|(_, value)| value.parse::<HeaderValue>().is_err()) {
        Some((name, _)) => Err(format!("the value of header {name} has characters headers cannot have")),
        None => Ok(()),
    }
}

/// Accepts DNS names made of valid labels.
fn valid_host(host: &str) -> bool {
    host.len() <= 253 && host.split('.').all(|label| valid_name(label).is_ok())
}

/// What a route takes for itself: a host and path, or a public port.
fn target(host: &str, path: &str, port: i32) -> String {
    if port == 0 { format!("{host}{path}") } else { format!("port {port}") }
}

/// Where the certificate of an Ingress's hosts comes from.
fn certificate_source(ingress: &v1::Ingress) -> String {
    if ingress.tls_passthrough {
        "its backends".into()
    } else if ingress.tls_secret.is_empty() {
        "ACME".into()
    } else {
        format!("secret {}/{}", ingress.meta.namespace, ingress.tls_secret)
    }
}

impl Hub {
    /// Refuses a host and path or a public TCP port that another Ingress of the
    /// class uses, and a second certificate for a host: every ingress node
    /// serves every Ingress, so all of them are global.
    async fn check_unused(&self, ingress: &v1::Ingress) -> Result<(), ConnectError> {
        let same_protocol = ListOptions::field("protocol", enum_name(ingress.protocol));
        let others = self.table::<v1::Ingress>().list(&same_protocol).await?;
        let identity = |i: &v1::Ingress| (i.meta.namespace.clone(), i.meta.name.clone());
        let (me, rules) = (identity(ingress), ingress.all_rules());
        for other in others.iter().filter(|o| identity(o) != me && o.class_name() == ingress.class_name()) {
            let (namespace, name) = identity(other);
            let host = ingress.all_hosts().iter().find(|h| other.all_hosts().contains(h));
            if ingress.protocol == IngressProtocol::Http && host.is_none() {
                continue;
            }
            let host = host.map_or("", |h| h);
            let taken = |r: &&v1::IngressRule| other.all_rules().iter().any(|o| (&o.path, o.port) == (&r.path, r.port));
            if let Some(rule) = rules.iter().find(taken) {
                let what = target(host, &rule.path, rule.port);
                return Err(ConnectError::already_exists(format!(
                    "{what} is already used by ingress {namespace}/{name}"
                )));
            }
            let (ours, theirs) = (certificate_source(ingress), certificate_source(other));
            if ours != theirs {
                return Err(ConnectError::failed_precondition(format!(
                    "host {host} takes its certificate from {theirs} in ingress {namespace}/{name}, not from {ours}"
                )));
            }
        }
        Ok(())
    }

    /// The status of an Ingress of the built-in class that needs certificates:
    /// whether all its hosts have one, and what is wrong with its Secret.
    async fn certificate_status(&self, ingress: &v1::Ingress) -> Result<Option<v1::IngressStatus>, Error> {
        if !ingress.terminates_tls() || !ingress.is_built_in() {
            return Ok(None);
        }
        let secrets = self.table::<v1::Secret>();
        let mut status = v1::IngressStatus { certificate_ready: true, ..Default::default() };
        if ingress.tls_secret.is_empty() {
            for host in ingress.all_hosts() {
                status.certificate_ready &= secrets.find(SYSTEM_NAMESPACE, &certificate_name(host)).await?.is_some();
            }
            return Ok(Some(status));
        }
        let checked = match secrets.find(&ingress.meta.namespace, &ingress.tls_secret).await? {
            Some(secret) => {
                let mut secret = Arc::unwrap_or_clone(secret);
                self.crypt.open_secret(&mut secret);
                check_secret(&secret, ingress.all_hosts())
            }
            None => Err(anyhow!("does not exist")),
        };
        if let Err(e) = checked {
            (status.certificate_ready, status.message) = (false, format!("secret {:?}: {e:#}", ingress.tls_secret));
        }
        Ok(Some(status))
    }

    /// Brings the status of Ingresses up to date after a certificate of theirs
    /// changed.
    pub(crate) async fn refresh_certificates(&self, ingresses: &[Arc<v1::Ingress>]) -> Result<(), Error> {
        for ingress in ingresses {
            let status = self.certificate_status(ingress).await?;
            self.change(&ingress.meta, |i: &mut v1::Ingress| {
                let changed = i.status.as_option() != status.as_ref();
                i.status = status.clone().into();
                changed
            })
            .await?;
        }
        Ok(())
    }
}

/// Checks that a Secret has a certificate for every host.
fn check_secret(secret: &v1::Secret, hosts: &[String]) -> anyhow::Result<()> {
    let text = |key| {
        let value = secret.data.get(key).with_context(|| format!("has no {key}"))?;
        std::str::from_utf8(value).with_context(|| format!("{key} is not PEM"))
    };
    let (cert_pem, key_pem) = (text("tls.crt")?, text("tls.key")?);
    // Any name stands for all that a wildcard covers.
    hosts.iter().try_for_each(|host| check_certificate(&host.replacen('*', "any", 1), cert_pem, key_pem))
}

api! { IngressService for Ingress {
    list: list_ingresses -> ListIngressesResponse,
    get: get_ingress,
    watch: watch_ingresses -> IngressEvent,
    create: create_ingress(CreateIngressRequest.ingress),
    update: update_ingress,
    delete: delete_ingress,
} }

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(path: &str, port: i32) -> v1::IngressRule {
        v1::IngressRule { path: path.into(), port, service: "web".into(), service_port: 80, ..Default::default() }
    }

    fn http() -> v1::Ingress {
        v1::Ingress { host: "a.com".into(), rules: vec![rule("/", 0)], ..Default::default() }
    }

    fn tcp() -> v1::Ingress {
        v1::Ingress { protocol: IngressProtocol::Tcp.into(), rules: vec![rule("", 25)], ..Default::default() }
    }

    fn set(headers: &[(&str, &str)]) -> v1::HeaderChanges {
        let set = headers.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
        v1::HeaderChanges { set, ..Default::default() }
    }

    #[test]
    fn valid() {
        let wildcard = || v1::Ingress { host: "*.a.com".into(), ..http() };
        for (name, mut ingress) in [
            ("rules", v1::Ingress { rules: vec![rule("", 0), rule("/api", 0)], ..http() }),
            ("hosts", v1::Ingress { host: String::new(), hosts: vec!["a.com".into(), "b.com".into()], ..http() }),
            ("tcp ports", v1::Ingress { rules: vec![rule("", 25), rule("", 26)], ..tcp() }),
            ("wildcard, secret", v1::Ingress { tls_secret: "cert".into(), ..wildcard() }),
            ("wildcard, passthrough", v1::Ingress { tls_passthrough: true, ..wildcard() }),
            ("wildcard, other class", v1::Ingress { class: "own".into(), ..wildcard() }),
            (
                "passthrough options",
                v1::Ingress {
                    tls_passthrough: true,
                    proxy_protocol: true,
                    timeout_seconds: 5,
                    allow_cidrs: vec!["::1/128".into()],
                    ..http()
                },
            ),
            (
                "https backend",
                v1::Ingress { backend_protocol: BackendProtocol::Https.into(), backend_ca: "ca".into(), ..http() },
            ),
            ("headers", v1::Ingress { request_headers: set(&[("X-A", "1")]).into(), ..http() }),
        ] {
            validate(&mut ingress).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(ingress.all_rules().iter().all(|r| r.path.is_empty() == (r.port != 0)), "{name}");
        }
    }

    /// The form with one route fills in and drops the same fields as ever.
    #[test]
    fn one_route() {
        let short = v1::Ingress { service: "web".into(), service_port: 80, port: 25, ..Default::default() };
        let mut http = v1::Ingress { host: "a.com".into(), ..short.clone() };
        validate(&mut http).unwrap();
        assert_eq!((http.protocol, &*http.path, http.port), (IngressProtocol::Http.into(), "/", 0));
        let mut tcp =
            v1::Ingress { protocol: IngressProtocol::Tcp.into(), host: "a.com".into(), path: "/".into(), ..short };
        validate(&mut tcp).unwrap();
        assert_eq!((&*tcp.host, &*tcp.path, tcp.port), ("", "", 25));
    }

    #[test]
    fn invalid() {
        let passthrough = || v1::Ingress { tls_passthrough: true, ..http() };
        let limit = |requests, seconds| v1::RateLimit { requests, seconds, ..Default::default() };
        let https = || v1::Ingress { backend_protocol: BackendProtocol::Https.into(), ..http() };
        for (mut ingress, want) in [
            (v1::Ingress { path: "/".into(), ..http() }, "use either rules, or path"),
            (v1::Ingress { hosts: vec!["b.com".into()], ..http() }, "use either host or hosts"),
            (v1::Ingress { host: String::new(), ..http() }, "host \"\" is not a valid DNS name"),
            (v1::Ingress { host: "a_b".into(), ..http() }, "is not a valid DNS name"),
            (v1::Ingress { host: "a.*.com".into(), tls_secret: "c".into(), ..http() }, "is not a valid DNS name"),
            (v1::Ingress { host: "*.a.com".into(), ..http() }, "needs tls_secret or tls_passthrough"),
            (
                v1::Ingress { host: String::new(), hosts: vec!["a.com".into(), "a.com".into()], ..http() },
                "is given twice",
            ),
            (v1::Ingress { hosts: vec!["a.com".into()], ..tcp() }, "hosts need protocol http"),
            (v1::Ingress { rules: Vec::new(), ..http() }, "service and service_port are required"),
            (v1::Ingress { rules: vec![rule("api", 0)], ..http() }, "path must start with /"),
            (v1::Ingress { rules: vec![rule("/", 25)], ..http() }, "port 25 needs protocol tcp"),
            (v1::Ingress { rules: vec![rule("/", 0), rule("", 0)], ..http() }, "/ has two rules"),
            (v1::Ingress { rules: vec![rule("/a", 25)], ..tcp() }, "path /a needs protocol http"),
            (v1::Ingress { rules: vec![rule("", 443)], ..tcp() }, "tcp port 443 is out of range or reserved"),
            (v1::Ingress { rules: vec![rule("", 25), rule("", 25)], ..tcp() }, "port 25 has two rules"),
            (v1::Ingress { tls_passthrough: true, ..tcp() }, "tls_passthrough needs protocol http"),
            (v1::Ingress { rules: vec![rule("/api", 0)], ..passthrough() }, "one rule without a path"),
            (v1::Ingress { sticky: true, ..passthrough() }, "sticky cannot be used with tls_passthrough"),
            (v1::Ingress { tls_secret: "c".into(), ..passthrough() }, "tls_secret cannot be used"),
            (v1::Ingress { max_body_bytes: 1, ..tcp() }, "max_body_bytes cannot be used with protocol tcp"),
            (v1::Ingress { max_body_bytes: -1, ..http() }, "must not be negative"),
            (https(), "needs either backend_ca or backend_skip_verify"),
            (v1::Ingress { backend_ca: "c".into(), backend_skip_verify: true, ..https() }, "needs either"),
            (v1::Ingress { backend_skip_verify: true, ..http() }, "need backend_protocol https"),
            (v1::Ingress { allow_cidrs: vec!["10.0.0.1".into()], ..http() }, "is not a CIDR"),
            (v1::Ingress { rate_limit: limit(0, 1).into(), ..http() }, "positive number of requests"),
            (v1::Ingress { rate_limit: limit(1, -1).into(), ..http() }, "positive number of requests"),
            (v1::Ingress { class: "Own Class".into(), ..http() }, "Own Class"),
            (v1::Ingress { request_headers: set(&[("Host", "b")]).into(), ..http() }, "is set by the ingress"),
            (v1::Ingress { request_headers: set(&[("a b", "c")]).into(), ..http() }, "is not a header name"),
            (
                v1::Ingress { response_headers: set(&[("a", "b\nc")]).into(), ..http() },
                "characters headers cannot have",
            ),
            (v1::Ingress { response_headers: set(&[("a", "1"), ("A", "2")]).into(), ..http() }, "is changed twice"),
        ] {
            let message = validate(&mut ingress).expect_err(want).message.unwrap();
            assert!(message.contains(want), "{message:?}, want {want:?}");
        }
    }
}
