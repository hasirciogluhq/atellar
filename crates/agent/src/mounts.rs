//! The env and mounts of a container from Configs and Secrets.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path};

use anyhow::{Context, Result, bail, ensure};
use atellar_api::{ResourceKind, v1};
use atellar_auth::SYSTEM_NAMESPACE;
use atellar_runtime::Mount;
use atellar_stream::{Items, key};
use v1::__buffa::oneof::{env_var, mount};

/// The keys of a referenced Config or Secret with their values.
fn values<'a>(
    data: &'a Items,
    namespace: &str,
    kind: &str,
    reference: &v1::KeyRef,
) -> Result<BTreeMap<&'a str, Cow<'a, [u8]>>> {
    let name = &reference.name;
    let object = data.get(&key(kind, &format!("{namespace}/{name}"))).and_then(|r| r.kind.as_ref());
    let mut values: BTreeMap<_, _> = match object {
        Some(ResourceKind::Config(c)) => c.data.iter().map(|(k, v)| (&**k, Cow::from(v.as_bytes()))).collect(),
        Some(ResourceKind::Secret(s)) => s.data.iter().map(|(k, v)| (&**k, Cow::from(&v[..]))).collect(),
        _ => bail!("{} {name} not found", kind.trim_end_matches('s')),
    };
    if !reference.key.is_empty() {
        values.retain(|k, _| *k == reference.key);
        ensure!(!values.is_empty(), "key {} not in {name}", reference.key);
    }
    Ok(values)
}

/// Resolves a container's env and mounts. Config and Secret files go under
/// `dir`, which is on tmpfs, so Secrets never reach a disk. An env var naming a
/// whole object expands to one variable per key, with the env var's name as
/// prefix. Files are rewritten in place, so a running container sees updated
/// objects in mounted directories and files.
pub fn materialize(dir: &Path, container: &v1::Container, data: &Items) -> Result<(Vec<String>, Vec<Mount>)> {
    let (namespace, spec) = (&container.meta.namespace, &container.spec);
    let mut env = Vec::new();
    for var in &spec.env {
        let (kind, reference) = match &var.source {
            Some(env_var::Source::Config(r)) => ("configs", r),
            Some(env_var::Source::Secret(r)) => ("secrets", r),
            Some(env_var::Source::Value(value)) => {
                env.push(format!("{}={value}", var.name));
                continue;
            }
            None => {
                env.push(format!("{}=", var.name));
                continue;
            }
        };
        for (key, value) in values(data, namespace, kind, reference)? {
            let key = if reference.key.is_empty() { key } else { "" };
            env.push(format!("{}{key}={}", var.name, String::from_utf8_lossy(&value)));
        }
    }
    let mut mounts = Vec::new();
    for (i, m) in spec.mounts.iter().enumerate() {
        let (kind, reference) = match &m.source {
            Some(mount::Source::Config(r)) => ("configs", r),
            Some(mount::Source::Secret(r)) => ("secrets", r),
            Some(mount::Source::HostPath(path)) => {
                ensure!(namespace == SYSTEM_NAMESPACE, "host path mounts are only allowed in {SYSTEM_NAMESPACE}");
                mounts.push(Mount { source: path.into(), target: (&m.path).into(), read_only: m.read_only });
                continue;
            }
            None => bail!("mount {} without a source", m.path),
        };
        let files = values(data, namespace, kind, reference)?;
        let source = dir.join(i.to_string());
        write_files(&source, &files).with_context(|| format!("mount {}", m.path))?;
        // Config and Secret mounts are always read-only.
        mounts.push(Mount { source: source.join(&reference.key), target: (&m.path).into(), read_only: true });
    }
    Ok((env, mounts))
}

/// Makes `dir` contain exactly `files`. Unchanged ones are not rewritten:
/// applications may watch them.
fn write_files(dir: &Path, files: &BTreeMap<&str, Cow<[u8]>>) -> Result<()> {
    fs::create_dir_all(dir)?;
    for (name, content) in files {
        // The API takes any key; one with a path in it would leave `dir`.
        let mut parts = Path::new(name).components();
        let plain = matches!((parts.next(), parts.next()), (Some(Component::Normal(part)), None) if part == *name);
        ensure!(plain, "key {name:?} is not a file name");
        let path = dir.join(name);
        match fs::read(&path) {
            Ok(old) if old == **content => {}
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => fs::write(&path, content)?,
        }
    }
    for file in fs::read_dir(dir)? {
        let file = file?;
        if !file.file_name().to_str().is_some_and(|name| files.contains_key(name)) {
            fs::remove_file(file.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use atellar_api::resource;

    use super::*;
    use crate::tests::{container, map};

    fn data() -> Items {
        let config =
            v1::Config { data: map([("mode", "prod".into()), ("level", "info".into())]), ..Default::default() };
        let secret = v1::Secret { data: map([("password", b"s3cret".to_vec())]), ..Default::default() };
        let hostile = v1::Config { data: map([("../x", "1".into())]), ..Default::default() };
        Items::from([
            ("configs/web/app".into(), resource(config).into()),
            ("configs/web/hostile".into(), resource(hostile).into()),
            ("secrets/web/db".into(), resource(secret).into()),
        ])
    }

    fn reference(name: &str, key: &str) -> Box<v1::KeyRef> {
        v1::KeyRef { name: name.into(), key: key.into(), ..Default::default() }.into()
    }

    fn with_env(env: Vec<(&str, env_var::Source)>) -> v1::Container {
        let mut c = container("api");
        c.spec.get_or_insert_default().env = env
            .into_iter()
            .map(|(name, source)| v1::EnvVar { name: name.into(), source: Some(source), ..Default::default() })
            .collect();
        c
    }

    fn with_mounts(namespace: &str, mounts: Vec<(&str, mount::Source)>) -> v1::Container {
        let mut c = container("api");
        c.meta.get_or_insert_default().namespace = namespace.into();
        c.spec.get_or_insert_default().mounts = mounts
            .into_iter()
            .map(|(path, source)| v1::Mount { path: path.into(), source: Some(source), ..Default::default() })
            .collect();
        c
    }

    #[test]
    fn env() {
        use env_var::Source::{Config, Secret, Value};
        for (name, env, want) in [
            (
                "values, keys and whole objects",
                vec![
                    ("A", Value("1".into())),
                    ("MODE", Config(reference("app", "mode"))),
                    ("APP_", Config(reference("app", ""))),
                    ("PW", Secret(reference("db", "password"))),
                ],
                Ok(vec!["A=1", "MODE=prod", "APP_level=info", "APP_mode=prod", "PW=s3cret"]),
            ),
            ("missing config", vec![("X", Config(reference("nope", "")))], Err("config nope not found")),
            ("missing secret", vec![("X", Secret(reference("app", "")))], Err("secret app not found")),
            ("missing key", vec![("X", Secret(reference("db", "user")))], Err("key user not in db")),
        ] {
            let got = materialize(Path::new("/unused"), &with_env(env), &data());
            match want {
                Ok(want) => assert_eq!(got.unwrap().0, want, "{name}"),
                Err(want) => assert_eq!(got.unwrap_err().to_string(), want, "{name}"),
            }
        }
    }

    #[test]
    fn mounts() {
        use mount::Source::{Config, HostPath, Secret};
        let dir = tempfile::tempdir().unwrap();
        let c = with_mounts(
            "web",
            vec![("/etc/app", Config(reference("app", ""))), ("/run/pw", Secret(reference("db", "password")))],
        );
        let (_, mounts) = materialize(dir.path(), &c, &data()).unwrap();
        let targets: Vec<_> = mounts.iter().map(|m| (m.target.to_str().unwrap(), m.read_only)).collect();
        assert_eq!(targets, [("/etc/app", true), ("/run/pw", true)]);
        assert_eq!(fs::read(mounts[0].source.join("mode")).unwrap(), b"prod");
        assert_eq!(fs::read(&mounts[1].source).unwrap(), b"s3cret");

        for (name, namespace, source, want) in [
            ("host path outside the system namespace", "web", HostPath("/var/log".into()), "only allowed in"),
            ("path as key", "web", Config(reference("hostile", "")), "is not a file name"),
        ] {
            let error = materialize(dir.path(), &with_mounts(namespace, vec![("/x", source)]), &data()).unwrap_err();
            assert!(format!("{error:#}").contains(want), "{name}: {error:#}");
        }
        let system = with_mounts(SYSTEM_NAMESPACE, vec![("/x", HostPath("/var/log".into()))]);
        let (_, mounts) = materialize(dir.path(), &system, &data()).unwrap();
        assert_eq!((mounts[0].source.to_str(), mounts[0].read_only), (Some("/var/log"), false));
    }

    /// A changed object reaches the files in place; what is the same is not
    /// touched and what is gone is removed.
    #[test]
    fn updates() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let c = with_mounts("web", vec![("/etc/app", mount::Source::Config(reference("app", "")))]);
        materialize(dir.path(), &c, &data()).unwrap();
        let file = |name: &str| dir.path().join("0").join(name);
        let (mode, level) = (fs::metadata(file("mode")).unwrap(), fs::metadata(file("level")).unwrap());

        let update = |values: &[(&str, &str)]| {
            let data = values.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            let config = resource(v1::Config { data, ..Default::default() });
            materialize(dir.path(), &c, &Items::from([("configs/web/app".into(), config.into())])).unwrap();
        };
        std::thread::sleep(std::time::Duration::from_millis(20));
        update(&[("mode", "dev"), ("level", "info")]);
        assert_eq!(fs::read(file("mode")).unwrap(), b"dev");
        assert_eq!(fs::metadata(file("mode")).unwrap().ino(), mode.ino());
        assert_eq!(fs::metadata(file("level")).unwrap().modified().unwrap(), level.modified().unwrap());
        update(&[("mode", "dev")]);
        assert!(!file("level").exists() && file("mode").exists());
    }
}
