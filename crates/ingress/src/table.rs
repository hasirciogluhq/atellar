use std::cmp::Reverse;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use atellar_api::v1;
use atellar_api::v1::__buffa::oneof::resource::Kind;
use atellar_origin::Target;
use percent_encoding::percent_decode_str;
use rand::seq::SliceRandom;
use rustls::sign::CertifiedKey;

const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
const TCP_TIMEOUT: Duration = Duration::from_secs(3600);
/// How many backends one connection or request tries.
const MAX_ATTEMPTS: usize = 3;
/// Certificates are renewed this long before they expire.
const RENEW_BEFORE: Duration = Duration::from_secs(30 * 24 * 3600);

/// Everything the ingress serves. It never changes: a change of the Manager's
/// feed makes a new one, which replaces it at once.
#[derive(Default)]
pub struct Table {
    /// HTTP routes by host, longest path first.
    pub hosts: HashMap<String, Vec<Arc<Route>>>,
    /// TCP routes by public port.
    pub tcp: HashMap<u16, Arc<Route>>,
    certificates: HashMap<String, Certificate>,
    /// Key authorizations of HTTP-01 challenges by token.
    pub tokens: HashMap<String, String>,
    /// TLS-ALPN-01 certificates by host.
    challenges: HashMap<String, Certificate>,
}

#[derive(Debug, PartialEq)]
pub struct Route {
    /// `namespace/name` of the Ingress.
    pub name: String,
    pub path: String,
    /// HTTP: until the response headers arrive. TCP: without data.
    pub timeout: Duration,
    pub proxy_protocol: bool,
    pub backends: Vec<Backend>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Backend {
    /// The backbone IP of its node.
    pub node: IpAddr,
    pub target: Target,
    /// In this cluster.
    pub local: bool,
}

#[derive(Clone)]
struct Certificate {
    /// What it was read from, to keep it while that stays the same.
    source: Arc<v1::Resource>,
    key: Arc<CertifiedKey>,
    not_after: SystemTime,
}

impl Table {
    /// Builds the table from the Manager's resources. Certificates that did not
    /// change are taken from `previous`.
    pub fn new<'a>(items: impl IntoIterator<Item = &'a Arc<v1::Resource>>, previous: &Self) -> Self {
        let mut table = Self::default();
        for item in items {
            match &item.kind {
                Some(Kind::IngressRoute(r)) if r.protocol == v1::IngressProtocol::Tcp => {
                    if let Ok(port) = u16::try_from(r.port) {
                        table.tcp.insert(port, Route::new(r, TCP_TIMEOUT).into());
                    }
                }
                Some(Kind::IngressRoute(r)) => {
                    table.hosts.entry(r.host.clone()).or_default().push(Route::new(r, HTTP_TIMEOUT).into());
                }
                Some(Kind::Certificate(c)) => {
                    let old = previous.certificates.get(&c.host);
                    table.certificates.extend(Certificate::entry(item, old, &c.host, &c.cert_pem, &c.key_pem));
                }
                Some(Kind::AcmeChallenge(c)) => {
                    table.tokens.insert(c.token.clone(), c.key_authorization.clone());
                    if !c.cert_pem.is_empty() {
                        let old = previous.challenges.get(&c.host);
                        table.challenges.extend(Certificate::entry(item, old, &c.host, &c.cert_pem, &c.key_pem));
                    }
                }
                _ => {}
            }
        }
        for routes in table.hosts.values_mut() {
            routes.sort_by(|a, b| (Reverse(a.path.len()), &a.name).cmp(&(Reverse(b.path.len()), &b.name)));
        }
        table
    }

    /// The route of `host` with the longest prefix of the percent-encoded
    /// `path`.
    pub fn route(&self, host: &str, path: &str) -> Option<&Arc<Route>> {
        let routes = self.hosts.get(&normal_host(host))?;
        let path: std::borrow::Cow<'_, [u8]> = percent_decode_str(path).into();
        routes.iter().find(|r| r.matches(&path))
    }

    /// The certificate for a TLS handshake by server name. ACME validators,
    /// which offer `acme-tls/1`, get the host's challenge certificate.
    pub fn certificate(&self, server_name: &str, validator: bool) -> Option<Arc<CertifiedKey>> {
        let certificates = if validator { &self.challenges } else { &self.certificates };
        Some(certificates.get(&normal_host(server_name))?.key.clone())
    }

    /// Whether `host` has no certificate or one due for renewal.
    pub fn needs_certificate(&self, host: &str, now: SystemTime) -> bool {
        self.certificates.get(host).is_none_or(|c| c.not_after < now + RENEW_BEFORE)
    }
}

impl Route {
    fn new(r: &v1::IngressRoute, default_timeout: Duration) -> Self {
        let timeout = match u64::try_from(r.timeout_seconds) {
            Ok(seconds @ 1..) => Duration::from_secs(seconds),
            _ => default_timeout,
        };
        Self {
            name: r.name.clone(),
            path: r.path.clone(),
            timeout,
            proxy_protocol: r.proxy_protocol,
            backends: r.backends.iter().filter_map(Backend::new).collect(),
        }
    }

    /// Prefixes match whole segments: /api matches /api and /api/x, not /apix.
    fn matches(&self, path: &[u8]) -> bool {
        path.strip_prefix(self.path.as_bytes())
            .is_some_and(|rest| rest.is_empty() || rest[0] == b'/' || self.path.ends_with('/'))
    }

    /// The backends one connection or request tries in order: those of this
    /// cluster first, each group in random order.
    pub fn candidates(&self) -> Vec<Backend> {
        let mut backends = self.backends.clone();
        backends.shuffle(&mut rand::rng());
        backends.sort_by_key(|b| !b.local);
        backends.truncate(MAX_ATTEMPTS);
        backends
    }
}

impl Backend {
    /// `None` for a backend without an address yet.
    fn new(b: &v1::IngressBackend) -> Option<Self> {
        let port = u16::try_from(b.port).ok().filter(|p| *p != 0)?;
        let addr = SocketAddr::new(b.ip.parse().ok()?, port);
        let target = Target { namespace_id: b.namespace_id, addr };
        Some(Self { node: b.node_backbone_ip.parse().ok()?, target, local: b.local })
    }
}

impl Certificate {
    /// The table entry of a certificate; a broken one is logged and left out.
    fn entry(
        source: &Arc<v1::Resource>,
        old: Option<&Self>,
        host: &str,
        cert_pem: &str,
        key_pem: &str,
    ) -> Option<(String, Self)> {
        let certificate = match old.filter(|old| Arc::ptr_eq(&old.source, source)) {
            Some(old) => Ok(old.clone()),
            None => Self::parse(source, cert_pem, key_pem),
        };
        match certificate {
            Ok(certificate) => Some((host.to_owned(), certificate)),
            Err(e) => {
                tracing::warn!(host, "ingress: bad certificate: {e:#}");
                None
            }
        }
    }

    fn parse(source: &Arc<v1::Resource>, cert_pem: &str, key_pem: &str) -> Result<Self> {
        let key = atellar_pki::certified_key(cert_pem, key_pem)?;
        let (_, leaf) = x509_parser::parse_x509_certificate(&key.cert[0])?;
        let not_after = UNIX_EPOCH + Duration::from_secs(leaf.validity().not_after.timestamp().max(0) as u64);
        Ok(Self { source: source.clone(), key: Arc::new(key), not_after })
    }
}

/// Lowercases a host name and drops a trailing dot.
fn normal_host(host: &str) -> String {
    host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use atellar_api::resource;
    use atellar_pki::testing::Pki;
    use atellar_pki::{Identity, Issued, Kind};

    use super::*;

    fn table(items: impl IntoIterator<Item = v1::Resource>) -> Table {
        let items: Vec<_> = items.into_iter().map(Arc::new).collect();
        Table::new(&items, &Table::default())
    }

    fn http_route(name: &str, host: &str, path: &str) -> v1::Resource {
        resource(v1::IngressRoute { name: name.into(), host: host.into(), path: path.into(), ..Default::default() })
    }

    #[test]
    fn matches_routes() {
        let table = table([
            http_route("web/root", "example.com", "/"),
            http_route("web/api", "example.com", "/api"),
            http_route("web/v2", "example.com", "/api/v2/"),
            http_route("web/other", "other.com", "/static"),
        ]);
        for (host, path, want) in [
            ("example.com", "/", Some("web/root")),
            ("example.com", "/index.html", Some("web/root")),
            ("example.com", "/api", Some("web/api")),
            ("example.com", "/api/users", Some("web/api")),
            ("example.com", "/apix", Some("web/root")),
            ("example.com", "/api/v2/x", Some("web/v2")),
            ("example.com", "/api/v2", Some("web/api")),
            ("example.com", "/%61pi/x", Some("web/api")),
            ("Example.COM.", "/api", Some("web/api")),
            ("other.com", "/static/a.css", Some("web/other")),
            ("other.com", "/", None),
            ("unknown.com", "/", None),
        ] {
            assert_eq!(table.route(host, path).map(|r| r.name.as_str()), want, "{host} {path}");
        }
    }

    #[test]
    fn reads_routes() {
        let backend = |node: &str, ip: &str, port| v1::IngressBackend {
            node_backbone_ip: node.into(),
            namespace_id: 7,
            ip: ip.into(),
            port,
            ..Default::default()
        };
        let table = table([
            resource(v1::IngressRoute {
                name: "db/pg".into(),
                protocol: v1::IngressProtocol::Tcp.into(),
                port: 5432,
                proxy_protocol: true,
                backends: vec![
                    backend("10.0.0.1", "10.128.0.5", 5432),
                    backend("bad", "10.128.0.6", 5432),
                    backend("10.0.0.2", "", 5432),
                    backend("10.0.0.2", "10.128.0.7", 0),
                    backend("10.0.0.2", "10.128.0.7", 65536),
                ],
                ..Default::default()
            }),
            resource(v1::IngressRoute { host: "example.com".into(), timeout_seconds: 5, ..Default::default() }),
            http_route("web/default", "default.com", "/"),
        ]);
        let target = Target { namespace_id: 7, addr: "10.128.0.5:5432".parse().unwrap() };
        let want = Route {
            name: "db/pg".into(),
            path: String::new(),
            timeout: TCP_TIMEOUT,
            proxy_protocol: true,
            backends: vec![Backend { node: "10.0.0.1".parse().unwrap(), target, local: false }],
        };
        assert_eq!(*table.tcp[&5432], want);
        assert_eq!(table.hosts["example.com"][0].timeout, Duration::from_secs(5));
        assert_eq!(table.hosts["default.com"][0].timeout, HTTP_TIMEOUT);
    }

    #[test]
    fn orders_candidates() {
        let backend = |i: u8, local| {
            let target = Target { namespace_id: 1, addr: "10.0.0.1:80".parse().unwrap() };
            Backend { node: [10, 0, 0, i].into(), target, local }
        };
        for (desc, backends, locals, want) in [
            ("none", vec![], 0, 0),
            ("remote only", vec![backend(1, false), backend(2, false)], 0, 2),
            ("local first", vec![backend(1, false), backend(2, true), backend(3, false), backend(4, true)], 2, 3),
            ("capped", (1..=5).map(|i| backend(i, true)).collect(), 3, 3),
        ] {
            let route =
                Route { name: desc.into(), path: "/".into(), timeout: HTTP_TIMEOUT, proxy_protocol: false, backends };
            let mut first = std::collections::HashSet::new();
            for _ in 0..50 {
                let got = route.candidates();
                assert_eq!(got.len(), want, "{desc}");
                assert!(got.iter().enumerate().all(|(i, b)| b.local == (i < locals)), "{desc}: {got:?}");
                first.extend(got.first().map(|b| b.node));
            }
            assert!(locals < 2 || first.len() > 1, "{desc}: the first choice never varied");
        }
    }

    #[test]
    fn picks_certificates() {
        const DAY: Duration = Duration::from_secs(24 * 3600);
        let (pki, now) = (Pki::default(), SystemTime::now());
        // Certificates of the test CA are valid for 90 days.
        let issue = |host: &str, issued| {
            pki.ca.issue(&Identity::new(Kind::Workload, "eu", "x").with_sans([host]), issued).unwrap()
        };
        let certificate = |host: &str, c: &Issued| {
            let (cert_pem, key_pem) = (c.cert_pem.clone(), c.key_pem.clone());
            resource(v1::Certificate { host: host.into(), cert_pem, key_pem, ..Default::default() })
        };
        let (a, b) = (issue("a.example.com", now), issue("b.example.com", now - 80 * DAY));
        let alpn = issue("a.example.com", now);
        let broken = Issued { cert_pem: "x".into(), key_pem: "y".into() };
        let challenge = resource(v1::AcmeChallenge {
            token: "tok".into(),
            key_authorization: "tok.thumb".into(),
            host: "a.example.com".into(),
            cert_pem: alpn.cert_pem.clone(),
            key_pem: alpn.key_pem.clone(),
            ..Default::default()
        });
        let items = [
            certificate("a.example.com", &a),
            certificate("b.example.com", &b),
            certificate("broken.example.com", &broken),
            challenge,
        ]
        .map(Arc::new);
        let table = Table::new(&items, &Table::default());
        let der = |c: &Issued| atellar_pki::certified_key(&c.cert_pem, &c.key_pem).unwrap().cert;
        for (desc, name, validator, want) in [
            ("by name", "a.example.com", false, Some(&a)),
            ("case and dot", "B.Example.Com.", false, Some(&b)),
            ("unknown", "c.example.com", false, None),
            ("broken", "broken.example.com", false, None),
            ("tls-alpn-01", "a.example.com", true, Some(&alpn)),
            ("tls-alpn-01 without challenge", "b.example.com", true, None),
        ] {
            assert_eq!(table.certificate(name, validator).map(|c| c.cert.clone()), want.map(der), "{desc}");
        }
        for (host, want) in [("a.example.com", false), ("b.example.com", true), ("c.example.com", true)] {
            assert_eq!(table.needs_certificate(host, now), want, "{host}");
        }

        // Unchanged certificates are not parsed again.
        let next = Table::new(&items, &table);
        let same = |validator| {
            let get = |t: &Table| t.certificate("a.example.com", validator).unwrap();
            Arc::ptr_eq(&get(&table), &get(&next))
        };
        assert!(same(false) && same(true));
    }
}
