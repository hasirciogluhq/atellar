//! Flags of the commands that create containers, and the parsers of flag
//! values. A parser reads an empty value, which is also a flag not given, as
//! unset.

use std::fmt::Display;
use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail, ensure};
use atellar_api::v1::__buffa::oneof::{env_var, mount, probe};
use atellar_api::{Enumeration, v1};
use clap::Args;

// Aliases, so clap takes a `Vec` or `Option` for one value.
/// Comma-separated values.
pub type List = Vec<String>;
pub type Labels = buffa::Map<String, String>;
type Probe = Option<v1::Probe>;

/// Shared by containers, deployments, daemonsets, jobs and cronjobs.
#[derive(Args)]
pub struct Spec {
    /// container image (required)
    #[arg(long)]
    image: String,
    /// entrypoint override, comma-separated
    #[arg(long, value_parser = list)]
    command: Vec<List>,
    /// arguments override, comma-separated
    #[arg(long, value_parser = list)]
    args: Vec<List>,
    /// working directory
    #[arg(long)]
    workdir: String,
    /// environment variable NAME=VALUE (repeatable)
    #[arg(long, value_parser = env_value)]
    env: Vec<v1::EnvVar>,
    /// NAME=CONFIG/KEY, or NAME=CONFIG for every key prefixed with NAME (repeatable)
    #[arg(long, value_parser = env_config)]
    env_config: Vec<v1::EnvVar>,
    /// NAME=SECRET/KEY, or NAME=SECRET for every key prefixed with NAME (repeatable)
    #[arg(long, value_parser = env_secret)]
    env_secret: Vec<v1::EnvVar>,
    /// every key of config/NAME or secret/NAME (repeatable)
    #[arg(long, value_parser = env_from)]
    env_from: Vec<v1::EnvVar>,
    /// PATH=CONFIG[/KEY]: a Config as a directory, or one key as a file (repeatable)
    #[arg(long, value_parser = mount_config)]
    mount_config: Vec<v1::Mount>,
    /// PATH=SECRET[/KEY] (repeatable)
    #[arg(long, value_parser = mount_secret)]
    mount_secret: Vec<v1::Mount>,
    /// PATH=HOSTPATH[:ro], system namespace only (repeatable)
    #[arg(long, value_parser = mount_host)]
    mount_host: Vec<v1::Mount>,
    /// CPU request for scheduling (500m, 2)
    #[arg(long, value_parser = parse_cpu)]
    cpu: i64,
    /// CPU limit
    #[arg(long, value_parser = parse_cpu)]
    cpu_limit: i64,
    /// memory request for scheduling (256Mi, 1Gi)
    #[arg(long, value_parser = parse_bytes)]
    memory: i64,
    /// memory limit
    #[arg(long, value_parser = parse_bytes)]
    memory_limit: i64,
    /// process limit
    #[arg(long, default_value_t = 0)]
    pids_limit: i64,
    /// egress limit in bits per second (100M, 1G)
    #[arg(long, value_parser = parse_bytes)]
    bandwidth: i64,
    /// restart policy: always, on-failure or no
    #[arg(long, value_parser = optional_enum::<v1::RestartPolicy>)]
    restart: v1::RestartPolicy,
    /// http:PORT/PATH, tcp:PORT or exec:COMMAND
    #[arg(long, value_parser = parse_probe)]
    startup_probe: Probe,
    /// http:PORT/PATH, tcp:PORT or exec:COMMAND
    #[arg(long, value_parser = parse_probe)]
    liveness_probe: Probe,
    /// http:PORT/PATH, tcp:PORT or exec:COMMAND
    #[arg(long, value_parser = parse_probe)]
    readiness_probe: Probe,
    /// use the node's network (system namespace only)
    #[arg(long)]
    host_network: bool,
    /// PORT[:TARGET][/udp] or FIRST-LAST[/udp]: opened at the public addresses of the
    /// node, if the namespace may (repeatable)
    #[arg(long, value_parser = parse_public_port)]
    public_port: Vec<v1::PublicPort>,
    /// role the containers have in their namespace; they get a credential for the Hub API
    #[arg(long)]
    role: String,
    /// all capabilities and devices (system namespace only)
    #[arg(long)]
    privileged: bool,
    /// container labels k=v (Service and NetworkPolicy selectors match them)
    #[arg(long, value_parser = labels)]
    label: Vec<Labels>,
    /// cluster labels k=v the workload must run in
    #[arg(long, value_parser = labels)]
    cluster_selector: Vec<Labels>,
    /// node labels k=v the containers must run on
    #[arg(long, value_parser = labels)]
    node_selector: Vec<Labels>,
}

impl Spec {
    /// The container template and placement of the flags.
    pub fn template(self) -> Result<(v1::Template, v1::Placement)> {
        ensure!(!self.image.is_empty(), "--image is required");
        let spec = v1::ContainerSpec {
            image: self.image,
            command: self.command.concat(),
            args: self.args.concat(),
            working_dir: self.workdir,
            env: [self.env_from, self.env, self.env_config, self.env_secret].concat(),
            mounts: [self.mount_config, self.mount_secret, self.mount_host].concat(),
            resources: v1::Resources {
                cpu_request_millis: self.cpu,
                cpu_limit_millis: self.cpu_limit,
                memory_request_bytes: self.memory,
                memory_limit_bytes: self.memory_limit,
                pids_limit: self.pids_limit,
                bandwidth_bps: self.bandwidth,
                ..Default::default()
            }
            .into(),
            restart_policy: self.restart.into(),
            startup_probe: self.startup_probe.into(),
            liveness_probe: self.liveness_probe.into(),
            readiness_probe: self.readiness_probe.into(),
            host_network: self.host_network,
            privileged: self.privileged,
            role: self.role,
            public_ports: self.public_port,
            ..Default::default()
        };
        let placement = v1::Placement {
            cluster_selector: merge(self.cluster_selector),
            node_selector: merge(self.node_selector),
            ..Default::default()
        };
        Ok((v1::Template { labels: merge(self.label), spec: spec.into(), ..Default::default() }, placement))
    }
}

/// Labels as `k=v,k2=v2`.
pub fn selector(labels: &Labels) -> String {
    let mut pairs: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
    pairs.sort();
    pairs.join(",")
}

/// Public ports as `80/tcp,20000-20999/udp`.
pub fn public_ports(ports: &[v1::PublicPort]) -> String {
    ports.iter().map(ToString::to_string).collect::<Vec<_>>().join(",")
}

/// The labels of a repeated flag as one map.
pub fn merge(labels: Vec<Labels>) -> Labels {
    labels.into_iter().flatten().collect()
}

/// Reads one CSV record: values with commas are quoted.
pub fn list(s: &str) -> Result<List> {
    let mut reader = csv::ReaderBuilder::new().has_headers(false).from_reader(s.as_bytes());
    Ok(reader.deserialize().next().transpose()?.unwrap_or_default())
}

/// Reads comma-separated k=v pairs.
pub fn labels(s: &str) -> Result<Labels> {
    list(s)?.iter().map(|kv| label(kv)).collect()
}

/// Reads k=v.
pub fn label(kv: &str) -> Result<(String, String)> {
    match kv.split_once('=') {
        Some((k, v)) if !k.is_empty() => Ok((k.into(), v.into())),
        _ => bail!("{kv:?}: want key=value"),
    }
}

fn env_value(s: &str) -> Result<v1::EnvVar> {
    let (name, value) = s.split_once('=').unwrap_or((s, ""));
    Ok(v1::EnvVar { name: name.into(), source: Some(env_var::Source::Value(value.into())), ..Default::default() })
}

fn env_config(s: &str) -> Result<v1::EnvVar> {
    let (name, config) = parse_ref(s)?;
    Ok(v1::EnvVar { name, source: Some(env_var::Source::Config(config.into())), ..Default::default() })
}

fn env_secret(s: &str) -> Result<v1::EnvVar> {
    let (name, secret) = parse_ref(s)?;
    Ok(v1::EnvVar { name, source: Some(env_var::Source::Secret(secret.into())), ..Default::default() })
}

fn env_from(s: &str) -> Result<v1::EnvVar> {
    let whole = |name: &str| v1::KeyRef { name: name.into(), ..Default::default() }.into();
    let source = match s.split_once('/') {
        Some(("config", name)) if !name.is_empty() => env_var::Source::Config(whole(name)),
        Some(("secret", name)) if !name.is_empty() => env_var::Source::Secret(whole(name)),
        _ => bail!("{s:?}: want config/NAME or secret/NAME"),
    };
    Ok(v1::EnvVar { source: Some(source), ..Default::default() })
}

fn mount_config(s: &str) -> Result<v1::Mount> {
    let (path, config) = parse_ref(s)?;
    let source = Some(mount::Source::Config(config.into()));
    Ok(v1::Mount { path, source, read_only: true, ..Default::default() })
}

fn mount_secret(s: &str) -> Result<v1::Mount> {
    let (path, secret) = parse_ref(s)?;
    let source = Some(mount::Source::Secret(secret.into()));
    Ok(v1::Mount { path, source, read_only: true, ..Default::default() })
}

fn mount_host(s: &str) -> Result<v1::Mount> {
    let (path, host) = s.split_once('=').with_context(|| format!("{s:?}: want PATH=HOSTPATH[:ro]"))?;
    let (host, read_only) = host.strip_suffix(":ro").map_or((host, false), |h| (h, true));
    let source = Some(mount::Source::HostPath(host.into()));
    Ok(v1::Mount { path: path.into(), source, read_only, ..Default::default() })
}

/// Reads NAME=OBJECT[/KEY].
fn parse_ref(s: &str) -> Result<(String, v1::KeyRef)> {
    match s.split_once('=') {
        Some((name, object)) if !name.is_empty() && !object.is_empty() => {
            let (object, key) = object.split_once('/').unwrap_or((object, ""));
            Ok((name.into(), v1::KeyRef { name: object.into(), key: key.into(), ..Default::default() }))
        }
        _ => bail!("{s:?}: want NAME=OBJECT[/KEY]"),
    }
}

/// Reads http:PORT/PATH, tcp:PORT or exec:COMMAND.
fn parse_probe(s: &str) -> Result<Probe> {
    if s.is_empty() {
        return Ok(None);
    }
    let handler: probe::Handler = match s.split_once(':').unwrap_or((s, "")) {
        ("exec", command) => {
            v1::ExecAction { command: command.split_whitespace().map(Into::into).collect(), ..Default::default() }
                .into()
        }
        ("tcp", p) => v1::TCPSocketAction { port: parse(p)?, ..Default::default() }.into(),
        ("http", target) => {
            let (p, path) = target.split_once('/').unwrap_or((target, ""));
            v1::HTTPGetAction { port: parse(p)?, path: format!("/{path}"), ..Default::default() }.into()
        }
        _ => bail!("{s:?}: want http:PORT/PATH, tcp:PORT or exec:COMMAND"),
    };
    Ok(Some(v1::Probe { handler: Some(handler), ..Default::default() }))
}

/// Reads PORT[:TARGET][/udp] or FIRST-LAST[/udp].
pub fn parse_public_port(s: &str) -> Result<v1::PublicPort> {
    let (ports, protocol) = parse_protocol(s)?;
    let (port, end_port, target_port) = match (ports.split_once('-'), ports.split_once(':')) {
        (Some((first, last)), _) => (parse(first)?, parse(last)?, 0),
        (_, Some((port, target))) => (parse(port)?, 0, parse(target)?),
        _ => (parse(ports)?, 0, 0),
    };
    Ok(v1::PublicPort { port, end_port, target_port, protocol: protocol.into(), ..Default::default() })
}

/// Splits a protocol, TCP by default, from the end of ports.
pub fn parse_protocol(s: &str) -> Result<(&str, v1::Protocol)> {
    Ok(match s.split_once('/') {
        Some((ports, protocol)) => (ports, parse_enum(protocol)?),
        None => (s, v1::Protocol::Tcp),
    })
}

/// Reads cores ("2", "0.5") or millicores ("500m") as millicores.
fn parse_cpu(s: &str) -> Result<i64> {
    if s.is_empty() {
        return Ok(0);
    }
    if let Some(millis) = s.strip_suffix('m') {
        return parse(millis);
    }
    let cores: f64 = parse(s)?;
    ensure!(cores.is_finite(), "want a number of cores or millicores");
    Ok((cores * 1000.0) as i64)
}

/// Reads a quantity with an optional SI (K, M, G, T) or binary (Ki, Mi, Gi,
/// Ti) suffix.
pub fn parse_bytes(s: &str) -> Result<i64> {
    const UNITS: [(&str, i64); 8] = [
        ("Ki", 1 << 10),
        ("Mi", 1 << 20),
        ("Gi", 1 << 30),
        ("Ti", 1 << 40),
        ("K", 1_000),
        ("M", 1_000_000),
        ("G", 1_000_000_000),
        ("T", 1_000_000_000_000),
    ];
    if s.is_empty() {
        return Ok(0);
    }
    let (number, unit) = UNITS.iter().find_map(|&(u, n)| Some((s.strip_suffix(u)?, n))).unwrap_or((s, 1));
    parse::<i64>(number)?.checked_mul(unit).context("too large")
}

/// Reads a number that is part of a flag value; clap shows only the outermost
/// error, so it names the part.
pub fn parse<T: FromStr<Err: Display>>(s: &str) -> Result<T> {
    s.parse().map_err(|e| anyhow!("{s:?}: {e}"))
}

/// Reads an enum value by its short name: "on-failure" for
/// `RESTART_POLICY_ON_FAILURE`.
pub fn parse_enum<E: Enumeration + 'static>(s: &str) -> Result<E> {
    let name = |e: &E| crate::print::enum_name((*e).into());
    let values = || E::values().iter().filter(|e| e.to_i32() != 0);
    let normal = s.to_lowercase().replace('_', "-");
    match values().find(|e| name(e) == normal) {
        Some(e) => Ok(*e),
        None => bail!("{s:?} is not one of {}", values().map(name).collect::<Vec<_>>().join(", ")),
    }
}

/// [`parse_enum`] of a flag that may stay unset.
pub fn optional_enum<E: Enumeration + Default + 'static>(s: &str) -> Result<E> {
    if s.is_empty() { Ok(E::default()) } else { parse_enum(s) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantities() {
        for (input, want) in [
            ("", Some(0)),
            ("500m", Some(500)),
            ("2", Some(2000)),
            ("0.5", Some(500)),
            ("x", None),
            ("xm", None),
            ("inf", None),
        ] {
            assert_eq!(parse_cpu(input).ok(), want, "{input}");
        }
        for (input, want) in [
            ("", Some(0)),
            ("12", Some(12)),
            ("64Mi", Some(64 << 20)),
            ("1Ti", Some(1 << 40)),
            ("1G", Some(1_000_000_000)),
            ("100M", Some(100_000_000)),
            ("1Q", None),
            ("Gi", None),
            ("9999999999Gi", None),
        ] {
            assert_eq!(parse_bytes(input).ok(), want, "{input}");
        }
    }

    #[test]
    fn enums() {
        for (input, want) in [
            ("always", Some(v1::RestartPolicy::Always)),
            ("on-failure", Some(v1::RestartPolicy::OnFailure)),
            ("ON_FAILURE", Some(v1::RestartPolicy::OnFailure)),
            ("unspecified", None),
            ("", None),
        ] {
            assert_eq!(parse_enum(input).ok(), want, "{input}");
        }
        let err = parse_enum::<v1::NetworkType>("public").unwrap_err().to_string();
        assert_eq!(err, r#""public" is not one of default, private"#);
        assert_eq!(optional_enum::<v1::RestartPolicy>("").unwrap(), v1::RestartPolicy::Unspecified);
    }

    #[test]
    fn lists_and_labels() {
        for (input, want) in
            [("", &[][..]), ("a", &["a"]), ("a,b,", &["a", "b", ""]), (r#"sh,-c,"a,b""#, &["sh", "-c", "a,b"])]
        {
            assert_eq!(list(input).unwrap(), want, "{input}");
        }
        assert_eq!(
            labels("a=b,c=d=e,f=").unwrap(),
            [("a", "b"), ("c", "d=e"), ("f", "")].map(|(k, v)| (k.into(), v.into())).into_iter().collect::<Labels>()
        );
        assert!(labels("a").is_err() && labels("=b").is_err());
    }

    #[test]
    fn probes() {
        let http = v1::HTTPGetAction { port: 80, path: "/healthz".into(), ..Default::default() };
        let exec = v1::ExecAction { command: vec!["ls".into(), "-l".into()], ..Default::default() };
        for (input, want) in [
            ("http:80/healthz", probe::Handler::from(http)),
            ("tcp:5432", v1::TCPSocketAction { port: 5432, ..Default::default() }.into()),
            ("exec:ls -l", exec.into()),
        ] {
            assert_eq!(parse_probe(input).unwrap().unwrap().handler, Some(want), "{input}");
        }
        assert_eq!(parse_probe("").unwrap(), None);
        for input in ["http:x/", "tcp:", "udp:1", "x"] {
            assert!(parse_probe(input).is_err(), "{input}");
        }
    }

    #[test]
    fn ports() {
        for (input, want) in [
            ("80", Some("80/tcp")),
            ("443/udp", Some("443/udp")),
            ("8080:80/tcp", Some("8080:80/tcp")),
            ("20000-20999/tcp", Some("20000-20999/tcp")),
            ("", None),
            ("80/", None),
            ("80/sctp", None),
            ("80-", None),
            ("80-90:8080", None),
            ("http:80", None),
        ] {
            assert_eq!(parse_public_port(input).ok().map(|p| p.to_string()).as_deref(), want, "{input}");
        }
        let ports = ["80", "53/udp"].map(|p| parse_public_port(p).unwrap());
        assert_eq!(public_ports(&ports), "80/tcp,53/udp");
    }

    #[test]
    fn sources() {
        let key = |name: &str, key: &str| v1::KeyRef { name: name.into(), key: key.into(), ..Default::default() };
        assert_eq!(parse_ref("A=app/mode").unwrap(), ("A".into(), key("app", "mode")));
        assert_eq!(parse_ref("A=app").unwrap(), ("A".into(), key("app", "")));
        for input in ["A", "=app", "A="] {
            assert!(parse_ref(input).is_err(), "{input}");
        }
        let whole = |s| env_from(s).map(|e| (e.name, e.source)).ok();
        assert_eq!(whole("config/app"), Some((String::new(), Some(env_var::Source::Config(key("app", "").into())))));
        assert_eq!(whole("secret/db"), Some((String::new(), Some(env_var::Source::Secret(key("db", "").into())))));
        for input in ["app", "config/", "configs/app"] {
            assert_eq!(whole(input), None, "{input}");
        }
        for (input, host, read_only) in [("/a=/b", "/b", false), ("/a=/b:ro", "/b", true)] {
            let m = mount_host(input).unwrap();
            assert_eq!(
                (&*m.path, m.source, m.read_only),
                ("/a", Some(mount::Source::HostPath(host.into())), read_only)
            );
        }
        assert!(mount_host("/a").is_err());
    }
}
