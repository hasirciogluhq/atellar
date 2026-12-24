//! What the `install` commands of the roles share.

use std::path::Path;

use anyhow::{Context, Result};
use atellar_host::Service;
use clap::parser::ValueSource;
use clap::{ArgMatches, Args, Command, FromArgMatches};
use url::Url;

use crate::Env;

/// The flags of "<role> run" as given to "<role> install": the ones set on the
/// command line or in the environment also go to the env file of the service.
pub struct Install<F> {
    pub flags: F,
    env_file: String,
}

impl<F: Args> Args for Install<F> {
    fn augment_args(cmd: Command) -> Command {
        F::augment_args(cmd)
    }

    fn augment_args_for_update(cmd: Command) -> Command {
        F::augment_args_for_update(cmd)
    }
}

impl<F: Args> FromArgMatches for Install<F> {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        let flags = F::augment_args(Command::new("flags"));
        let mut lines: Vec<String> = Vec::new();
        for flag in flags.get_arguments() {
            let id = flag.get_id().as_str();
            let set = matches!(matches.value_source(id), Some(ValueSource::CommandLine | ValueSource::EnvVariable));
            if let (true, Some(name), Some(mut values)) = (set, flag.get_env(), matches.get_raw(id)) {
                let value = values.next_back().unwrap_or_default().to_string_lossy();
                lines.push(format!("{}=\"{}\"\n", name.to_string_lossy(), quote(&value)));
            }
        }
        lines.sort();
        Ok(Self { flags: F::from_arg_matches(matches)?, env_file: lines.concat() })
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

/// Escapes a value for double quotes, which systemd's `EnvironmentFile` and a
/// POSIX shell (OpenRC sources the file) read alike.
fn quote(value: &str) -> String {
    value.chars().fold(String::new(), |mut out, c| {
        if matches!(c, '\\' | '"' | '$' | '`') {
            out.push('\\');
        }
        out.push(c);
        out
    })
}

impl<F> Install<F> {
    /// Installs and starts the service `atellar-<role>`, which runs
    /// "<role> run" after the services `after`, and prints what to do next.
    pub fn run(self, env: &mut Env<'_>, role: &str, description: &str, after: &[&str], next: &str) -> Result<()> {
        let env_file = format!("/etc/atellar/{role}.env");
        env.host.write_file(&env_file, self.env_file.as_bytes(), 0o600)?;
        let name = format!("atellar-{role}");
        env.host.install(&Service { name: &name, description, args: &[role, "run"], env_file: &env_file, after })?;
        Ok(writeln!(env.out, "{name} installed and started\n{next}")?)
    }
}

/// Fails unless "<role> join" saved the credentials the service needs.
pub fn joined(env: &Env<'_>, credentials: &Path, role: &str) -> Result<()> {
    let path = env.host.path(credentials);
    path.metadata().with_context(|| format!("{}; run \"atellar {role} join\" first", path.display())).map(drop)
}

/// The PostgreSQL service when the database is on this host (loopback or a Unix
/// socket), so the role starts after it.
pub fn local_postgres(database_url: &str) -> Result<&'static [&'static str]> {
    let host = if database_url.is_empty() {
        return Ok(&[]);
    } else if database_url.contains("://") {
        let url = Url::parse(database_url).context("database URL")?;
        let host = url.query_pairs().find(|(key, _)| key == "host").map(|(_, host)| host.into_owned());
        host.or_else(|| url.host_str().map(Into::into))
    } else {
        database_url.split_whitespace().find_map(|kv| kv.strip_prefix("host=")).map(|h| h.trim_matches('\'').into())
    };
    let host = host.filter(|h| !h.is_empty()).or_else(|| std::env::var("PGHOST").ok()).unwrap_or_default();
    let host = host.trim_matches(['[', ']']);
    let loopback = host.parse().is_ok_and(|ip: std::net::IpAddr| ip.is_loopback());
    let local = host.is_empty() || host == "localhost" || host.starts_with('/') || loopback;
    Ok(if local { &["postgresql"] } else { &[] })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_databases() {
        for (url, local) in [
            ("", false),
            ("postgres://a:b@localhost/atellar?sslmode=disable", true),
            ("postgres://127.0.0.1:5432/atellar", true),
            ("postgres://[::1]/atellar", true),
            ("postgres:///atellar?host=/run/postgresql", true),
            ("postgres://db.internal/atellar", false),
            ("host=/run/postgresql dbname=atellar", true),
            ("host=db.internal dbname=atellar", false),
            ("dbname=atellar", true),
        ] {
            assert_eq!(!local_postgres(url).unwrap().is_empty(), local, "{url}");
        }
        assert!(local_postgres("postgres://a:b:c@[x/atellar").is_err());
    }
}
