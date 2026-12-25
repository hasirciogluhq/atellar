use std::collections::HashMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use atellar_api::v1;
use atellar_backbone::PrivateKey;
use serde::{Deserialize, Serialize};

/// What `atellar agent join` gets through the Manager. The agent rewrites the
/// file when it renews them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Credentials {
    /// `host:port` of the cluster's Manager replicas.
    pub managers: Vec<String>,
    pub cluster: String,
    pub node: String,
    pub backbone_ip: String,
    pub api_key: String,
    pub ca_pem: String,
    pub cert_pem: String,
    pub key_pem: String,
    /// The node's WireGuard private key (base64).
    pub wireguard_key: String,
}

impl Credentials {
    pub fn load(path: &Path) -> Result<Self> {
        let load = || -> Result<Self> {
            let c: Self = serde_json::from_slice(&fs::read(path)?)?;
            let complete =
                !(c.managers.is_empty() || [&c.node, &c.api_key, &c.wireguard_key].iter().any(|v| v.is_empty()));
            ensure!(complete, "credentials are incomplete; run `atellar agent join` again");
            Ok(c)
        };
        load().with_context(|| path.display().to_string())
    }

    /// Writes the file atomically, readable by its owner only.
    pub fn save(&self, path: &Path) -> Result<()> {
        atellar_host::write_private(path, &serde_json::to_vec_pretty(self)?).context("save credentials")
    }
}

/// Registers this node through a Manager using a node join token; the Manager
/// is trusted through the CA hash printed with the token. A standby replica
/// names the leader, which is asked instead.
pub async fn join(
    managers: Vec<String>,
    token: &str,
    ca_hash: &str,
    name: &str,
    labels: HashMap<String, String>,
) -> Result<Credentials> {
    let first = managers.first().context("no Manager address")?;
    let ca_pem = atellar_pki::fetch_ca(first, ca_hash.parse()?).await?;
    let wireguard = PrivateKey::generate();
    let request = atellar_pki::certificate_request()?;
    let register = v1::RegisterNodeRequest {
        token: token.to_owned(),
        name: name.to_owned(),
        labels: labels.into_iter().collect(),
        wireguard_public_key: wireguard.public_key(),
        csr_pem: request.csr_pem,
        ..Default::default()
    };
    let ask = async |addr: &str| {
        let (transport, config) = atellar_pki::connect(&ca_pem, addr, None)?;
        let client = v1::ManagerServiceClient::new(transport, config);
        Ok::<_, anyhow::Error>(client.register_node(register.clone()).await.map(|r| r.into_owned()))
    };
    let joined = match ask(first).await? {
        Err(e) => match atellar_stream::leader(&e) {
            Some(leader) => ask(leader).await?,
            None => Err(e),
        },
        joined => joined,
    }?;
    Ok(Credentials {
        managers,
        cluster: joined.cluster,
        node: joined.node,
        backbone_ip: joined.backbone_ip,
        api_key: joined.api_key,
        ca_pem: joined.ca_pem,
        cert_pem: joined.cert_pem,
        key_pem: request.key_pem,
        wireguard_key: wireguard.to_base64(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The format of existing installations.
    const FILE: &str = r#"{
  "managers": [
    "10.0.0.1:7443",
    "10.0.0.2:7443"
  ],
  "cluster": "eu",
  "node": "n1",
  "backbone_ip": "100.64.0.1",
  "api_key": "atl.x",
  "ca_pem": "ca\n",
  "cert_pem": "cert\n",
  "key_pem": "key\n",
  "wireguard_key": "d2c="
}"#;

    #[test]
    fn file_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.json");
        fs::write(&path, FILE).unwrap();
        let c = Credentials::load(&path).unwrap();
        assert_eq!((c.managers.len(), c.node.as_str(), c.wireguard_key.as_str()), (2, "n1", "d2c="));
        c.save(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), FILE);
    }

    #[test]
    fn incomplete_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.json");
        for (from, to) in [
            (r#""node": "n1""#, r#""node": """#),
            (r#""api_key": "atl.x","#, ""),
            (r#""wireguard_key": "d2c=""#, r#""wireguard_key": """#),
            ("\n    \"10.0.0.1:7443\",\n    \"10.0.0.2:7443\"\n  ", ""),
        ] {
            fs::write(&path, FILE.replace(from, to)).unwrap();
            let error = format!("{:#}", Credentials::load(&path).unwrap_err());
            assert!(error.contains("run `atellar agent join` again"), "{to}: {error}");
        }
    }
}
