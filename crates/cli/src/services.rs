use anyhow::{Result, bail};
use atellar_api::v1;
use clap::Subcommand;

use crate::Env;
use crate::kinds::{self, Namespace, kind};
use crate::print::{age, enum_name};
use crate::spec::{self, Labels, parse, parse_enum};

kind!(Service: namespaced "services", Verb, services {
    list_services, watch_services, get get_service, delete delete_service
}, |s| {
    "NAMESPACE": s.meta.namespace,
    "NAME": s.meta.name,
    "MODE": enum_name(s.mode),
    "IPV4": s.status.ipv4,
    "IPV6": s.status.ipv6,
    "PORTS": s.ports.iter()
        .map(|p| format!("{}:{}/{}", p.port, p.target_port, enum_name(p.protocol)))
        .collect::<Vec<_>>()
        .join(","),
    "READY": s.status.ready_backends,
    "AGE": age(&s.meta),
});

#[derive(Subcommand)]
pub enum Verb {
    /// Give ready containers matching a selector one name
    Create {
        name: String,
        #[command(flatten)]
        ns: Namespace,
        /// container labels k=v
        #[arg(long, value_parser = spec::labels)]
        selector: Vec<Labels>,
        /// [NAME:]PORT[:TARGET][/udp] (repeatable)
        #[arg(long, value_parser = parse_port)]
        port: Vec<v1::ServicePort>,
        /// vip (stable service IPs) or dns (names resolve to the backends)
        #[arg(long, default_value = "vip", value_parser = parse_enum::<v1::ServiceMode>)]
        mode: v1::ServiceMode,
    },
}

impl kinds::Verb for Verb {
    async fn run(self, env: &mut Env<'_>) -> Result<()> {
        let Verb::Create { name, ns, selector, port, mode } = self;
        let service = v1::Service {
            meta: ns.meta(name).into(),
            selector: spec::merge(selector),
            ports: port,
            mode: mode.into(),
            ..Default::default()
        };
        let req = v1::CreateServiceRequest { service: service.into(), ..Default::default() };
        let created = env.hub().await?.services.create_service(req).await?;
        env.print(&[created.into_owned()])
    }
}

/// Reads [NAME:]PORT[:TARGET][/udp].
fn parse_port(s: &str) -> Result<v1::ServicePort> {
    let (ports, protocol) = s.split_once('/').unwrap_or((s, ""));
    let protocol = if protocol.is_empty() { v1::Protocol::Tcp } else { parse_enum(protocol)? };
    let mut parts: Vec<&str> = ports.split(':').collect();
    let name = if parts[0].parse::<i32>().is_err() { parts.remove(0) } else { "" };
    let (port, target) = match parts[..] {
        [port] => (port, port),
        [port, target] => (port, target),
        _ => bail!("port {s:?}: want [NAME:]PORT[:TARGET][/udp]"),
    };
    Ok(v1::ServicePort {
        name: name.into(),
        port: parse(port)?,
        target_port: parse(target)?,
        protocol: protocol.into(),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports() {
        let port = |name: &str, port, target_port, protocol: v1::Protocol| v1::ServicePort {
            name: name.into(),
            port,
            target_port,
            protocol: protocol.into(),
            ..Default::default()
        };
        for (input, want) in [
            ("80", Some(port("", 80, 80, v1::Protocol::Tcp))),
            ("80:8080", Some(port("", 80, 8080, v1::Protocol::Tcp))),
            ("http:80:8080", Some(port("http", 80, 8080, v1::Protocol::Tcp))),
            ("dns:53/udp", Some(port("dns", 53, 53, v1::Protocol::Udp))),
            ("http", None),
            ("80:81:82", None),
            ("80:x", None),
            ("80/sctp", None),
        ] {
            assert_eq!(parse_port(input).ok(), want, "{input}");
        }
    }
}
