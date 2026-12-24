use anyhow::{Result, bail, ensure};
use atellar_api::v1;
use clap::Subcommand;

use crate::Env;
use crate::kinds::{self, Namespace, kind};
use crate::print::{age, enum_name, yes_no};
use crate::spec::{List, label, list, optional_enum, parse, parse_bytes, parse_enum};

kind!(Ingress: namespaced "ingresses", Verb, ingresses {
    list_ingresses, watch_ingresses, get get_ingress, delete delete_ingress
}, |i| {
    "NAMESPACE": i.meta.namespace,
    "NAME": i.meta.name,
    "PROTOCOL": enum_name(i.protocol),
    "HOST": i.all_hosts().join(","),
    "PATH": rules(i, |r| r.path.clone()),
    "PORT": rules(i, |r| r.port.to_string()),
    "SERVICE": rules(i, |r| format!("{}:{}", r.service, r.service_port)),
    "CERT": yes_no(i.status.certificate_ready),
    "AGE": age(&i.meta),
});

/// One column of every rule.
fn rules(ingress: &v1::Ingress, column: impl Fn(&v1::IngressRule) -> String) -> String {
    ingress.all_rules().iter().map(column).collect::<Vec<_>>().join(",")
}

// Aliases, so clap takes them for one value.
type Header = (String, String);
type RateLimit = Option<v1::RateLimit>;

/// A value of --path or --port, with its own Service if it names one.
#[derive(Clone, Debug, PartialEq)]
struct Route {
    /// The path or port.
    on: String,
    service: String,
    service_port: i32,
    timeout: i32,
}

/// Reads ON or ON=SERVICE:PORT[,timeout=SECONDS]. Paths may contain "=", so
/// only a complete target counts as one.
fn route(s: &str) -> Result<Route> {
    let target = || {
        let (value, timeout) = match s.rsplit_once(",timeout=") {
            Some((value, timeout)) => (value, timeout.parse().ok()?),
            None => (s, 0),
        };
        let (on, target) = value.rsplit_once('=')?;
        let (service, port) = target.split_once(':').filter(|(service, _)| !service.is_empty())?;
        Some(Route { on: on.into(), service: service.into(), service_port: port.parse().ok()?, timeout })
    };
    Ok(target().unwrap_or_else(|| Route { on: s.into(), service: String::new(), service_port: 0, timeout: 0 }))
}

/// Reads the value of --port.
fn port_route(s: &str) -> Result<Route> {
    let route = route(s)?;
    parse::<i32>(&route.on)?;
    Ok(route)
}

/// Reads REQUESTS[/s|m|h].
fn rate_limit(s: &str) -> Result<RateLimit> {
    if s.is_empty() {
        return Ok(None);
    }
    let (requests, unit) = s.split_once('/').unwrap_or((s, "s"));
    let seconds = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => bail!("{s:?}: want REQUESTS/s, /m or /h"),
    };
    Ok(Some(v1::RateLimit { requests: parse(requests)?, seconds, ..Default::default() }))
}

fn header_changes(set: Vec<Header>, remove: Vec<String>) -> Option<v1::HeaderChanges> {
    let any = !set.is_empty() || !remove.is_empty();
    any.then(|| v1::HeaderChanges { set: set.into_iter().collect(), remove, ..Default::default() })
}

#[derive(Subcommand)]
pub enum Verb {
    /// Publish Services through the ingress nodes
    #[command(long_about = "Publish Services through the ingress nodes: HTTPS by host and path
(certificates from Let's Encrypt or a Secret), or public TCP ports with
--protocol tcp.

  atellar ingresses create web --host a.com --service web --service-port 80
  atellar ingresses create web --host a.com --path /api=api:8080 --path /=web:80
  atellar ingresses create db --protocol tcp --port 5432=db:5432")]
    Create(Box<Create>),
}

#[derive(clap::Args)]
pub struct Create {
    name: String,
    #[command(flatten)]
    ns: Namespace,
    /// http or tcp
    #[arg(long, default_value = "http", value_parser = parse_enum::<v1::IngressProtocol>)]
    protocol: v1::IngressProtocol,
    /// http: host name, or *.DOMAIN with --tls-secret or --tls-passthrough (repeatable)
    #[arg(long)]
    host: Vec<String>,
    /// http: path prefix, or PATH=SERVICE:PORT[,timeout=SECONDS] (repeatable)
    #[arg(long, default_value = "/", value_parser = route)]
    path: Vec<Route>,
    /// tcp: public port on the ingress nodes, or PORT=SERVICE:PORT[,timeout=SECONDS] (repeatable)
    #[arg(long, default_value = "0", value_parser = port_route)]
    port: Vec<Route>,
    /// backend Service of paths and ports without their own
    #[arg(long)]
    service: String,
    /// backend Service port
    #[arg(long, default_value_t = 0)]
    service_port: i32,
    /// tcp: send a PROXY protocol v2 header
    #[arg(long)]
    proxy_protocol: bool,
    /// idle timeout in seconds (0 = default)
    #[arg(long, default_value_t = 0)]
    timeout: i32,
    /// ingress class; empty means the built-in ingress
    #[arg(long)]
    class: String,
    /// Secret with the certificate of the hosts (tls.crt, tls.key) instead of one from ACME
    #[arg(long)]
    tls_secret: String,
    /// pass TLS connections to the Service unopened, by server name
    #[arg(long)]
    tls_passthrough: bool,
    /// serve plain HTTP too instead of redirecting it to HTTPS
    #[arg(long)]
    no_https_redirect: bool,
    /// remove the matched path prefix from requests
    #[arg(long)]
    strip_prefix: bool,
    /// set a request header NAME=VALUE (repeatable)
    #[arg(long, value_parser = label)]
    request_header: Vec<Header>,
    /// remove a request header (repeatable)
    #[arg(long)]
    remove_request_header: Vec<String>,
    /// set a response header NAME=VALUE (repeatable)
    #[arg(long, value_parser = label)]
    response_header: Vec<Header>,
    /// remove a response header (repeatable)
    #[arg(long)]
    remove_response_header: Vec<String>,
    /// protocol of the Services: http1 (default), h2c (gRPC) or https
    #[arg(long, value_parser = optional_enum::<v1::BackendProtocol>)]
    backend_protocol: v1::BackendProtocol,
    /// Config with the CA (ca.crt) of https backends
    #[arg(long)]
    backend_ca: String,
    /// accept any certificate of https backends
    #[arg(long)]
    backend_skip_verify: bool,
    /// client addresses to serve, comma-separated CIDRs (repeatable); others are refused
    #[arg(long, value_parser = list)]
    allow_cidr: Vec<List>,
    /// requests per client address: 100/s, 100/m or 100/h
    #[arg(long, value_parser = rate_limit)]
    rate_limit: RateLimit,
    /// largest request body (10Mi)
    #[arg(long, value_parser = parse_bytes)]
    max_body: i64,
    /// keep each client on one container with a cookie
    #[arg(long)]
    sticky: bool,
    /// log every request on the ingress nodes
    #[arg(long)]
    access_log: bool,
}

impl Create {
    fn ingress(self) -> Result<v1::Ingress> {
        let mut hosts = self.host;
        hosts.retain(|h| !h.is_empty());
        let mut ingress = v1::Ingress {
            meta: self.ns.meta(self.name).into(),
            protocol: self.protocol.into(),
            proxy_protocol: self.proxy_protocol,
            timeout_seconds: self.timeout,
            class: self.class,
            tls_secret: self.tls_secret,
            tls_passthrough: self.tls_passthrough,
            no_https_redirect: self.no_https_redirect,
            strip_prefix: self.strip_prefix,
            request_headers: header_changes(self.request_header, self.remove_request_header).into(),
            response_headers: header_changes(self.response_header, self.remove_response_header).into(),
            backend_protocol: self.backend_protocol.into(),
            backend_ca: self.backend_ca,
            backend_skip_verify: self.backend_skip_verify,
            allow_cidrs: self.allow_cidr.concat(),
            rate_limit: self.rate_limit.into(),
            max_body_bytes: self.max_body,
            sticky: self.sticky,
            access_log: self.access_log,
            ..Default::default()
        };
        if hosts.len() > 1 {
            ingress.hosts = hosts;
        } else {
            ingress.host = hosts.pop().unwrap_or_default();
        }
        if let ([path], [port]) = (&*self.path, &*self.port)
            && path.service.is_empty()
            && port.service.is_empty()
        {
            (ingress.path, ingress.port) = (path.on.clone(), parse(&port.on)?);
            (ingress.service, ingress.service_port) = (self.service, self.service_port);
            return Ok(ingress);
        }
        // What stands for a flag not given makes no rule.
        let tcp = self.protocol == v1::IngressProtocol::Tcp;
        let paths = self.path.into_iter().filter(|r| !(tcp && r.on == "/" && r.service.is_empty()));
        let ports = self.port.into_iter().filter(|r| r.on != "0");
        let mut service_used = self.service.is_empty();
        let routes =
            paths.map(|r| (r.on.clone(), 0, r)).chain(ports.map(|r| (String::new(), r.on.parse().unwrap_or(0), r)));
        for (path, port, mut route) in routes {
            if route.service.is_empty() {
                ensure!(!self.service.is_empty(), "{} needs =SERVICE:PORT, or --service", route.on);
                (route.service, route.service_port) = (self.service.clone(), self.service_port);
                service_used = true;
            }
            ingress.rules.push(v1::IngressRule {
                path,
                port,
                service: route.service,
                service_port: route.service_port,
                timeout_seconds: route.timeout,
                ..Default::default()
            });
        }
        ensure!(service_used, "every path and port names its own Service, so --service has no use");
        Ok(ingress)
    }
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let Verb::Create(create) = self;
        let req = v1::CreateIngressRequest { ingress: create.ingress()?.into(), ..Default::default() };
        let created = env.hub().await?.ingresses.create_ingress(req).await?;
        env.print(&[created.into_owned()])
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        verb: Verb,
    }

    fn create(flags: &str) -> Result<v1::Ingress> {
        use clap::{CommandFactory, FromArgMatches};
        let args = ["ingresses", "create", "web"].into_iter().chain(flags.split_whitespace());
        let matches = crate::adapt(Cli::command()).try_get_matches_from(args)?;
        let Verb::Create(create) = Cli::from_arg_matches(&matches)?.verb;
        let mut ingress = create.ingress()?;
        assert_eq!(ingress.meta.name, "web");
        ingress.meta = Default::default();
        Ok(ingress)
    }

    fn rule(path: &str, port: i32, service: &str, service_port: i32, timeout_seconds: i32) -> v1::IngressRule {
        let (path, service) = (path.into(), service.into());
        v1::IngressRule { path, port, service, service_port, timeout_seconds, ..Default::default() }
    }

    #[test]
    fn flags() {
        let http = || v1::Ingress { protocol: v1::IngressProtocol::Http.into(), ..Default::default() };
        let tcp = || v1::Ingress { protocol: v1::IngressProtocol::Tcp.into(), ..Default::default() };
        let one = |ingress| v1::Ingress { path: "/".into(), service: "web".into(), service_port: 80, ..ingress };
        let cases = [
            ("--host a.com --service web --service-port 80", Ok(v1::Ingress { host: "a.com".into(), ..one(http()) })),
            (
                "--host a.com --path /a=b --service web --service-port 80 --timeout 5",
                Ok(v1::Ingress { host: "a.com".into(), path: "/a=b".into(), timeout_seconds: 5, ..one(http()) }),
            ),
            (
                "--protocol tcp --port 25 --service web --service-port 80 --proxy-protocol",
                Ok(v1::Ingress { port: 25, proxy_protocol: true, ..one(tcp()) }),
            ),
            (
                "--host a.com --host *.b.com --path /api=api:8080,timeout=9 --path / --service web --service-port 80",
                Ok(v1::Ingress {
                    hosts: vec!["a.com".into(), "*.b.com".into()],
                    rules: vec![rule("/api", 0, "api", 8080, 9), rule("/", 0, "web", 80, 0)],
                    ..http()
                }),
            ),
            (
                "--protocol tcp --port 25=mail:2525 --port 5432=db:5432",
                Ok(v1::Ingress { rules: vec![rule("", 25, "mail", 2525, 0), rule("", 5432, "db", 5432, 0)], ..tcp() }),
            ),
            (
                "--host a.com --service web --service-port 80 --class own --tls-secret cert --no-https-redirect \
                 --strip-prefix --request-header X-A=1=2 --remove-request-header Cookie --response-header X-B= \
                 --remove-response-header Server --backend-protocol https --backend-ca ca --allow-cidr \
                 10.0.0.0/8,::1/128 --allow-cidr 192.0.2.0/24 --rate-limit 100/m --max-body 10Mi --sticky --access-log",
                Ok(v1::Ingress {
                    host: "a.com".into(),
                    class: "own".into(),
                    tls_secret: "cert".into(),
                    no_https_redirect: true,
                    strip_prefix: true,
                    request_headers: header_changes(vec![("X-A".into(), "1=2".into())], vec!["Cookie".into()]).into(),
                    response_headers: header_changes(vec![("X-B".into(), "".into())], vec!["Server".into()]).into(),
                    backend_protocol: v1::BackendProtocol::Https.into(),
                    backend_ca: "ca".into(),
                    allow_cidrs: vec!["10.0.0.0/8".into(), "::1/128".into(), "192.0.2.0/24".into()],
                    rate_limit: v1::RateLimit { requests: 100, seconds: 60, ..Default::default() }.into(),
                    max_body_bytes: 10 << 20,
                    sticky: true,
                    access_log: true,
                    ..one(http())
                }),
            ),
            (
                "--host a.com --tls-passthrough --backend-skip-verify --rate-limit 5 --service web --service-port 80",
                Ok(v1::Ingress {
                    host: "a.com".into(),
                    tls_passthrough: true,
                    backend_skip_verify: true,
                    rate_limit: v1::RateLimit { requests: 5, seconds: 1, ..Default::default() }.into(),
                    ..one(http())
                }),
            ),
            ("--path /api=api:8080 --path /", Err("/ needs =SERVICE:PORT, or --service")),
            ("--path /=api:8080 --service web", Err("--service has no use")),
            ("--port x", Err("\"x\"")),
            ("--rate-limit 5/d", Err("want REQUESTS/s, /m or /h")),
            ("--backend-protocol h3", Err("is not one of http1, h2c, https")),
        ];
        for (flags, want) in cases {
            match (create(flags), want) {
                (Ok(got), Ok(want)) => assert_eq!(got, want, "{flags}"),
                (Err(e), Err(want)) => assert!(e.to_string().contains(want), "{flags}: {e}"),
                (got, _) => panic!("{flags}: {got:?}"),
            }
        }
    }
}
