use anyhow::{Context, Result, bail};
use sqlx::ConnectOptions;
use sqlx::postgres::PgConnectOptions;
use url::Url;

/// Parameters of the connection itself. Every other one is a server setting,
/// such as `search_path`. sqlx warns about those it does not support.
const CLIENT_PARAMS: &[&str] = &[
    "application_name",
    "connect_timeout",
    "dbname",
    "host",
    "hostaddr",
    "options",
    "passfile",
    "password",
    "port",
    "service",
    "servicefile",
    "sslcert",
    "sslkey",
    "sslmode",
    "sslpassword",
    "sslrootcert",
    "sslsni",
    "target_session_attrs",
    "user",
];

pub(super) struct Options {
    pub connect: PgConnectOptions,
    pub max_connections: Option<u32>,
}

/// Parses a `postgres://` URL or a libpq `key=value` string.
pub(super) fn parse(s: &str) -> Result<Options> {
    let (mut url, params) = if s.starts_with("postgres://") || s.starts_with("postgresql://") {
        let url = Url::parse(s)?;
        let params = url.query_pairs().into_owned().collect();
        (url, params)
    } else {
        (Url::parse("postgres://")?, key_values(s)?)
    };
    let mut max_connections = None;
    url.set_query(None);
    for (key, value) in params {
        match key.as_str() {
            "pool_max_conns" => max_connections = Some(value.parse().context("pool_max_conns")?),
            "database" => drop(url.query_pairs_mut().append_pair("dbname", &value)),
            k if CLIENT_PARAMS.contains(&k) || k.starts_with("pool_") => {
                url.query_pairs_mut().append_pair(k, &value);
            }
            k => drop(url.query_pairs_mut().append_pair(&format!("options[{k}]"), &value)),
        }
    }
    Ok(Options { connect: PgConnectOptions::from_url(&url)?, max_connections })
}

/// Parses `key=value key='quoted \' value'`.
fn key_values(s: &str) -> Result<Vec<(String, String)>> {
    let mut params = Vec::new();
    let mut rest = s.trim_start();
    while !rest.is_empty() {
        let Some((key, value)) = rest.split_once('=') else { bail!("want a postgres:// URL or key=value pairs") };
        let value = value.trim_start();
        let quoted = value.starts_with('\'');
        let mut chars = value.char_indices().skip(usize::from(quoted));
        let mut out = String::new();
        rest = loop {
            match chars.next() {
                Some((_, '\\')) => out.extend(chars.next().map(|(_, c)| c)),
                Some((i, '\'')) if quoted => break &value[i + 1..],
                Some((i, c)) if !quoted && c.is_whitespace() => break &value[i..],
                Some((_, c)) => out.push(c),
                None if quoted => bail!("unterminated quoted value of {:?}", key.trim()),
                None => break "",
            }
        }
        .trim_start();
        params.push((key.trim().to_owned(), out));
    }
    Ok(params)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_and_key_values() {
        let cases = [
            ("postgres://u:p%40@db:5433/atellar?sslmode=disable", "u db 5433 atellar", None, None),
            ("postgresql://u@db/atellar?search_path=a", "u db 5432 atellar", Some("-c search_path=a"), None),
            (
                "postgres://u@db/x?database=y&pool_max_conns=7&work_mem=1MB",
                "u db 5432 y",
                Some("-c work_mem=1MB"),
                Some(7),
            ),
            ("host=db user=u dbname=atellar", "u db 5432 atellar", None, None),
            (
                r"host = db  port=1 user='a \'b' dbname=c\ d search_path=''",
                "a 'b db 1 c d",
                Some("-c search_path="),
                None,
            ),
        ];
        for (s, want, server, max) in cases {
            let o = parse(s).unwrap();
            let c = &o.connect;
            let got = format!("{} {} {} {}", c.get_username(), c.get_host(), c.get_port(), c.get_database().unwrap());
            assert_eq!((got.as_str(), c.get_options(), o.max_connections), (want, server, max), "{s}");
        }
        let socket = parse("postgres:///atellar?host=/run/postgresql").unwrap().connect;
        assert_eq!(socket.get_socket().unwrap().to_str(), Some("/run/postgresql"));
        for s in ["atellar", "host='db", "postgres://db/x?pool_max_conns=a", "postgres://db/x?sslmode=a"] {
            assert!(parse(s).is_err(), "{s}");
        }
    }
}
