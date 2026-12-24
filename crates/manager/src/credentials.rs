use std::fs::{self, File, Permissions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use atellar_api::v1;
use base64::prelude::{BASE64_STANDARD, Engine};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// What `atellar manager join` gets from the Hub. It is the Manager's
/// configuration, not state: every replica of a cluster may use a copy, and
/// the Manager rewrites its file when it renews them.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Credentials {
    /// `host:port`.
    pub hub: String,
    pub cluster: String,
    pub api_key: String,
    pub ca_pem: String,
    pub cert_pem: String,
    pub key_pem: String,
    /// Signs and verifies node and workload tokens offline.
    #[serde(serialize_with = "encode", deserialize_with = "decode")]
    pub cluster_key: Vec<u8>,
}

fn encode<S: Serializer>(key: &[u8], s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&BASE64_STANDARD.encode(key))
}

fn decode<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    BASE64_STANDARD.decode(String::deserialize(d)?).map_err(serde::de::Error::custom)
}

impl Credentials {
    pub fn load(path: &Path) -> Result<Self> {
        let read = || -> Result<Self> { Ok(serde_json::from_slice(&fs::read(path)?)?) };
        let c = read().with_context(|| format!("credentials {}", path.display()))?;
        ensure!(
            !c.hub.is_empty() && !c.cluster.is_empty() && !c.api_key.is_empty() && !c.cluster_key.is_empty(),
            "credentials are incomplete; run `atellar manager join` again"
        );
        Ok(c)
    }

    /// Writes the file atomically, readable by its owner only.
    pub fn save(&self, path: &Path) -> Result<()> {
        let write = || -> Result<()> {
            if let Some(dir) = path.parent().filter(|dir| !dir.exists()) {
                fs::create_dir_all(dir)?;
                fs::set_permissions(dir, Permissions::from_mode(0o700))?;
            }
            let mut temporary = path.as_os_str().to_owned();
            temporary.push(".tmp");
            let mut file = File::options().write(true).create(true).truncate(true).mode(0o600).open(&temporary)?;
            file.write_all(&serde_json::to_vec_pretty(self)?)?;
            file.sync_all()?;
            Ok(fs::rename(&temporary, path)?)
        };
        write().with_context(|| format!("save credentials {}", path.display()))
    }
}

/// Registers this Manager with the Hub at `hub` (`host:port`) using a manager
/// join token. The Hub is trusted through the CA hash printed with the token.
pub async fn join(hub: &str, token: &str, ca_hash: &str) -> Result<Credentials> {
    let ca_pem = atellar_pki::fetch_ca(hub, ca_hash.parse()?).await?;
    let request = atellar_pki::certificate_request()?;
    let (transport, config) = atellar_pki::connect(&ca_pem, hub, None)?;
    let register =
        v1::RegisterManagerRequest { token: token.to_owned(), csr_pem: request.csr_pem, ..Default::default() };
    let joined = v1::HubServiceClient::new(transport, config).register_manager(register).await?.into_owned();
    Ok(Credentials {
        hub: hub.to_owned(),
        cluster: joined.cluster,
        api_key: joined.api_key,
        ca_pem: joined.ca_pem,
        cert_pem: joined.cert_pem,
        key_pem: request.key_pem,
        cluster_key: joined.cluster_key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the Go implementation writes.
    const FILE: &str = r#"{
  "hub": "hub:7440",
  "cluster": "eu",
  "api_key": "key",
  "ca_pem": "ca\n",
  "cert_pem": "cert\n",
  "key_pem": "private\n",
  "cluster_key": "AAEC/w=="
}"#;

    #[test]
    fn file_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("etc/manager.json");
        fs::create_dir(path.parent().unwrap()).unwrap();
        fs::write(&path, FILE).unwrap();
        let credentials = Credentials::load(&path).unwrap();
        assert_eq!((credentials.cluster.as_str(), credentials.cluster_key.as_slice()), ("eu", &[0, 1, 2, 255][..]));

        let path = dir.path().join("new/manager.json");
        credentials.save(&path).unwrap();
        credentials.save(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), FILE);
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700));
    }

    #[test]
    fn incomplete_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manager.json");
        assert!(Credentials::load(&path).is_err());
        for field in ["hub", "cluster", "api_key", "cluster_key"] {
            let mut file: serde_json::Value = serde_json::from_str(FILE).unwrap();
            file.as_object_mut().unwrap().remove(field);
            fs::write(&path, file.to_string()).unwrap();
            assert!(Credentials::load(&path).is_err(), "{field}");
        }
    }
}
