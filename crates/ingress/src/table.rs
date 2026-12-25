use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use atellar_api::v1;
use atellar_api::v1::__buffa::oneof::resource::Kind;
use atellar_origin::Target;
use percent_encoding::{percent_decode, percent_decode_str};
use rand::seq::SliceRandom;
use rustls::sign::CertifiedKey;
use sha2::{Digest, Sha256};

use crate::options::Options;
use crate::upstream::Upstream;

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
    /// HTTP routes by host, longest path first. A host may be a wildcard, here
    /// and in the other maps by host.
    pub hosts: HashMap<String, Vec<Arc<Route>>>,
    /// Routes of TLS connections that are passed on as they are, by host.
    pub passthrough: HashMap<String, Arc<Route>>,
    /// TCP routes by public port.
    pub tcp: HashMap<u16, Arc<Route>>,
    /// By `namespace/name`.
    pub ingresses: HashMap<String, Arc<Options>>,
    /// Hosts whose Ingress brings its own certificate.
    own_certificates: HashSet<String>,
    certificates: HashMap<String, Certificate>,
    /// Key authorizations of HTTP-01 challenges by token.
    pub tokens: HashMap<String, String>,
    /// TLS-ALPN-01 certificates by host.
    challenges: HashMap<String, Certificate>,
}

#[derive(Debug)]
pub struct Route {
    /// Of its Ingress.
    pub options: Arc<Options>,
    pub path: String,
    /// HTTP: until the response headers arrive. TCP: without data.
    pub timeout: Duration,
    pub proxy_protocol: bool,
    pub backends: Vec<Backend>,
    /// `None` when the certificates of HTTPS backends cannot be verified.
    pub upstream: Option<Upstream>,
    pub sticky: Option<Sticky>,
}

/// How clients of a sticky route find their backend again. Every ingress node
/// gives a backend the same ID.
#[derive(Debug)]
pub struct Sticky {
    /// Name of the cookie, one per route.
    pub cookie: String,
    ids: Vec<(String, Backend)>,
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
    /// change are taken from `previous`, and so is what an Ingress counts and
    /// limits.
    pub fn new<'a>(items: impl IntoIterator<Item = &'a Arc<v1::Resource>>, previous: &Self) -> Self {
        let mut table = Self::default();
        for item in items {
            match &item.kind {
                Some(Kind::IngressRoute(r)) => table.add(r, previous),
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
            routes.sort_by(|a, b| {
                (Reverse(a.path.len()), &a.options.name).cmp(&(Reverse(b.path.len()), &b.options.name))
            });
        }
        // A Secret that is replaced by deleting it first is gone for a moment.
        for host in &table.own_certificates {
            if let Some(old) = previous.certificates.get(host) {
                table.certificates.entry(host.clone()).or_insert_with(|| old.clone());
            }
        }
        table
    }

    fn add(&mut self, r: &v1::IngressRoute, previous: &Self) {
        // A Manager of an earlier version sends only the route.
        let alone = v1::Ingress { host: r.host.clone(), ..Default::default() };
        let ingress = r.ingress.as_option().unwrap_or(&alone);
        let options = self.ingresses.entry(r.name.clone()).or_insert_with(|| {
            let previous = previous.ingresses.get(&r.name).map(|p| &**p);
            Options::new(&r.name, ingress, &r.backend_ca_pem, previous).into()
        });
        if r.protocol == v1::IngressProtocol::Tcp {
            if let Ok(port) = u16::try_from(r.port) {
                self.tcp.insert(port, Route::new(r, options, TCP_TIMEOUT).into());
            }
            return;
        }
        let hosts = ingress.all_hosts().iter().cloned();
        if ingress.tls_passthrough {
            let route = Arc::new(Route::new(r, options, TCP_TIMEOUT));
            self.passthrough.extend(hosts.map(|h| (h, route.clone())));
            return;
        }
        let route = Arc::new(Route::new(r, options, HTTP_TIMEOUT));
        for host in hosts {
            if !ingress.tls_secret.is_empty() {
                self.own_certificates.insert(host.clone());
            }
            self.hosts.entry(host).or_default().push(route.clone());
        }
    }

    /// The route of `host` with the longest prefix of the percent-encoded
    /// `path`. A path with dot segments has none: clients resolve them before
    /// they send a request, and a backend that does would serve another path
    /// than the one whose Ingress let the request in.
    pub fn route(&self, host: &str, path: &str) -> Option<&Arc<Route>> {
        let host = normal_host(host);
        let routes = by_host(&self.hosts, &host).filter(|_| !self.passthrough.contains_key(&host))?;
        if has_dot_segments(path) {
            return None;
        }
        routes.iter().find(|r| r.strip(path).is_some())
    }

    /// The route of a TLS connection that is passed on, by server name. The
    /// exact host decides before a wildcard.
    pub fn passthrough(&self, server_name: &str) -> Option<&Arc<Route>> {
        let host = normal_host(server_name);
        by_host(&self.passthrough, &host).filter(|_| !self.hosts.contains_key(&host))
    }

    /// The certificate for a TLS handshake by server name. ACME validators,
    /// which offer `acme-tls/1`, get the host's challenge certificate.
    pub fn certificate(&self, server_name: &str, validator: bool) -> Option<Arc<CertifiedKey>> {
        let certificates = if validator { &self.challenges } else { &self.certificates };
        Some(by_host(certificates, &normal_host(server_name))?.key.clone())
    }

    /// Whether `host` needs a certificate from ACME: it has none or one due for
    /// renewal, and does not bring its own.
    pub fn needs_certificate(&self, host: &str, now: SystemTime) -> bool {
        !self.own_certificates.contains(host)
            && self.certificates.get(host).is_none_or(|c| c.not_after < now + RENEW_BEFORE)
    }
}

impl Route {
    fn new(r: &v1::IngressRoute, options: &Arc<Options>, default_timeout: Duration) -> Self {
        let timeout = match u64::try_from(r.timeout_seconds) {
            Ok(seconds @ 1..) => Duration::from_secs(seconds),
            _ => default_timeout,
        };
        let backends: Vec<_> = r.backends.iter().filter_map(Backend::new).collect();
        Self {
            options: options.clone(),
            path: r.path.clone(),
            timeout,
            proxy_protocol: r.proxy_protocol,
            sticky: options.sticky.then(|| Sticky::new(&r.name, &r.path, &backends)),
            backends,
            upstream: options.upstream(&r.backend_name),
        }
    }

    /// The percent-encoded `path` without the prefix of this route; `None` when
    /// it has another one. Prefixes match whole segments: /api matches /api and
    /// /api/x, not /apix. Repeated slashes count as one, as in many backends:
    /// //api is no way around the Ingress of /api.
    pub fn strip<'a>(&self, path: &'a str) -> Option<&'a str> {
        let mut rest = path.as_bytes();
        for byte in self.path.trim_end_matches('/').bytes() {
            rest = strip_byte(rest, byte)?;
            while byte == b'/'
                && let Some(more) = strip_byte(rest, b'/')
            {
                rest = more;
            }
        }
        let whole = rest.is_empty() && !self.path.ends_with('/') || strip_byte(rest, b'/').is_some();
        whole.then(|| &path[path.len() - rest.len()..])
    }

    /// The backends one connection or request tries in order: the preferred
    /// one, then those of this cluster, each group in random order.
    pub fn candidates(&self, preferred: Option<Backend>) -> Vec<Backend> {
        let mut backends = self.backends.clone();
        backends.shuffle(&mut rand::rng());
        backends.sort_by_key(|b| (Some(*b) != preferred, !b.local));
        backends.truncate(MAX_ATTEMPTS);
        backends
    }
}

impl Sticky {
    fn new(ingress: &str, path: &str, backends: &[Backend]) -> Self {
        let id =
            |text: String| -> String { Sha256::digest(text)[..8].iter().map(|byte| format!("{byte:02x}")).collect() };
        Self {
            cookie: format!("atellar-{}", id(format!("{ingress} {path}"))),
            ids: backends.iter().map(|b| (id(format!("{} {:?}", b.node, b.target)), *b)).collect(),
        }
    }

    /// The backend with an ID, if it is still there.
    pub fn backend(&self, id: &str) -> Option<Backend> {
        self.ids.iter().find(|(i, _)| i == id).map(|(_, b)| *b)
    }

    pub fn id(&self, backend: &Backend) -> Option<&str> {
        self.ids.iter().find(|(_, b)| b == backend).map(|(i, _)| i.as_str())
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
    /// The table entry of a certificate. A broken one is logged, and the old
    /// one of the host stays.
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
                Some((host.to_owned(), Self { source: source.clone(), ..old?.clone() }))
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

/// The percent-encoded `path` after its first byte, if that is `byte`.
fn strip_byte(path: &[u8], byte: u8) -> Option<&[u8]> {
    let encoded = matches!(path, [b'%', a, b, ..] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit());
    let (first, rest) = path.split_at_checked(if encoded { 3 } else { 1 })?;
    percent_decode(first).eq([byte]).then_some(rest)
}

/// Whether a percent-encoded path has a segment `.` or `..`, also as backends
/// may read it: with encoded or back slashes, or with parameters (`..;a=b`).
fn has_dot_segments(path: &str) -> bool {
    let path: Vec<u8> = percent_decode_str(path).collect();
    let mut segments = path.split(|b| matches!(b, b'/' | b'\\'));
    segments.any(|s| matches!(s.split(|b| *b == b';').next(), Some(b"." | b"..")))
}

/// The value of the host, or of the wildcard it matches.
fn by_host<'a, V>(map: &'a HashMap<String, V>, host: &str) -> Option<&'a V> {
    map.get(host).or_else(|| map.get(&format!("*.{}", host.split_once('.')?.1)))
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
            ("example.com", "/x/../api", None),
            ("example.com", "/x/%2E%2e/api", None),
            ("example.com", "/./api", None),
            ("example.com", "/x/..;/api", None),
            ("example.com", "/x/..%2fapi", None),
            ("example.com", "/x/..\\api", None),
            ("example.com", "/..x/...", Some("web/root")),
            ("example.com", "//api//v2//x", Some("web/v2")),
            ("example.com", "/%2fapi", Some("web/api")),
            ("example.com", "/\u{e9}", Some("web/root")),
            ("other.com", "/", None),
            ("unknown.com", "/", None),
        ] {
            assert_eq!(table.route(host, path).map(|r| r.options.name.as_str()), want, "{host} {path}");
        }
    }

    fn ingress_route(name: &str, path: &str, ingress: v1::Ingress) -> v1::Resource {
        let (name, path) = (name.into(), path.into());
        resource(v1::IngressRoute { name, path, ingress: ingress.into(), ..Default::default() })
    }

    /// The exact host decides before a wildcard, also between routes that are
    /// passed on and routes that are not.
    #[test]
    fn matches_wildcards() {
        let hosts = |hosts: &[&str]| v1::Ingress {
            hosts: hosts.iter().map(|h| (*h).into()).collect(),
            tls_secret: "cert".into(),
            ..Default::default()
        };
        let passed = |names: &[&str]| v1::Ingress { tls_passthrough: true, tls_secret: String::new(), ..hosts(names) };
        let table = table([
            ingress_route("web/any", "/", hosts(&["*.a.com", "b.com"])),
            ingress_route("web/one", "/", hosts(&["one.a.com", "x.c.com"])),
            ingress_route("web/raw", "/", passed(&["raw.a.com", "*.c.com"])),
        ]);
        for (host, http, passthrough) in [
            ("two.a.com", Some("web/any"), None),
            ("One.A.com", Some("web/one"), None),
            ("b.com", Some("web/any"), None),
            ("raw.a.com", None, Some("web/raw")),
            ("y.c.com", None, Some("web/raw")),
            ("x.c.com", Some("web/one"), None),
            ("a.com", None, None),
            ("deep.two.a.com", None, None),
        ] {
            let name = |r: Option<&Arc<Route>>| r.map(|r| r.options.name.clone());
            assert_eq!(name(table.route(host, "/")).as_deref(), http, "{host}");
            assert_eq!(name(table.passthrough(host)).as_deref(), passthrough, "{host}");
        }
        assert!(!table.needs_certificate("b.com", SystemTime::now()), "it brings its own");
    }

    #[test]
    fn strips_prefixes() {
        for (prefix, path, want) in [
            ("/", "/x", "/x"),
            ("/api", "/api", ""),
            ("/api", "/api/x", "/x"),
            ("/api/", "/api/x", "/x"),
            ("/api", "/%61pi/%78", "/%78"),
            ("/a%zz", "/a%zz/x", "/x"),
            ("/api/v1", "//api%2F/v1//x", "//x"),
        ] {
            let table = table([http_route("web/api", "a.com", prefix)]);
            assert_eq!(table.route("a.com", path).unwrap().strip(path), Some(want), "{prefix} {path}");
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
        let pg = &table.tcp[&5432];
        assert_eq!((pg.options.name.as_str(), pg.timeout, pg.proxy_protocol), ("db/pg", TCP_TIMEOUT, true));
        assert_eq!(pg.backends, [Backend { node: "10.0.0.1".parse().unwrap(), target, local: false }]);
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
            let options = Arc::new(Options::new(desc, &v1::Ingress::default(), "", None));
            let route = Route { backends, ..Route::new(&v1::IngressRoute::default(), &options, HTTP_TIMEOUT) };
            let mut first = std::collections::HashSet::new();
            for _ in 0..50 {
                let got = route.candidates(None);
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
