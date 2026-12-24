use anyhow::{Result, anyhow, ensure};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use clap::{Args, Subcommand};
use ipnet::{Ipv4Net, Ipv6Net};

use crate::install::{Install, local_postgres};
use crate::{Env, run_role};

macro_rules! keys_help {
    () => {
        "The secret key encrypts Secrets and the CA key: 32 bytes, base64. Pass a
comma-separated list to rotate keys; the first encrypts, the others only
decrypt, and values under older keys are re-encrypted on start."
    };
}

#[derive(Subcommand)]
pub enum Command {
    /// Run the Hub process (the service manager runs this)
    #[command(long_about = concat!("Run the Hub. Every flag can also be set from the environment variable
shown in its help text.

", keys_help!()))]
    Run(Box<Flags>),
    /// Install and start the atellar-hub service
    #[command(long_about = concat!("Install the Hub as the service atellar-hub (systemd or OpenRC) and start it.
The flags are those of \"hub run\"; the ones set on the command line or in
the environment are saved to /etc/atellar/hub.env (mode 0600, it holds
the admin token, the secret key and the database URL), which the service
reads on start. Run it again to change them. The service starts after
PostgreSQL when the database URL points at this host.

", keys_help!()))]
    Install(Box<Install<Flags>>),
}

/// Values that clap must not take for one value per item.
type SecretKeys = Vec<Vec<u8>>;
type Names = Vec<String>;
type Pem = Vec<u8>;

/// The flags of hub run and hub install.
#[derive(Args)]
pub struct Flags {
    /// listen address
    #[arg(long, env = "ATELLAR_LISTEN", default_value = ":7440")]
    listen: String,
    /// host:port other Hubs sharing the database reach this one at; required for several Hubs, which also need
    /// the same admin token and secret keys
    #[arg(long, env = "ATELLAR_ADVERTISE")]
    advertise: String,
    /// PostgreSQL URL
    #[arg(long, env = "ATELLAR_DATABASE_URL")]
    database_url: String,
    /// bootstrap admin token
    #[arg(long, env = "ATELLAR_ADMIN_TOKEN")]
    admin_token: String,
    /// secret encryption keys, base64, comma-separated
    #[arg(long, env = "ATELLAR_SECRET_KEY", value_parser = secret_keys)]
    secret_key: SecretKeys,
    /// extra certificate names or IPs, comma-separated
    #[arg(long, env = "ATELLAR_SAN", value_parser = names)]
    san: Names,
    /// image of the DNS and ingress DaemonSets
    #[arg(long, env = "ATELLAR_SYSTEM_IMAGE",
        default_value = concat!("ghcr.io/hasirciogluhq/atellar:v", env!("CARGO_PKG_VERSION")))]
    system_image: String,
    /// ACME directory of the ingress certificates; empty means Let's Encrypt
    #[arg(long, env = "ATELLAR_ACME_DIRECTORY")]
    acme_directory: String,
    /// contact email of the ACME account
    #[arg(long, env = "ATELLAR_ACME_EMAIL")]
    acme_email: String,
    /// PEM file of the ACME server's CA when it is not publicly trusted
    #[arg(long, env = "ATELLAR_ACME_CA", value_parser = read_file)]
    acme_ca: Pem,
    /// IPv4 addresses of containers in Default namespaces
    #[arg(long, env = "ATELLAR_DEFAULT_POOL_V4", default_value = "10.128.0.0/9", value_parser = pool::<Ipv4Net>)]
    default_pool_v4: Ipv4Net,
    /// IPv6 addresses of containers in Default namespaces
    #[arg(long, env = "ATELLAR_DEFAULT_POOL_V6", default_value = "fd00:a7e1:1::/48", value_parser = pool::<Ipv6Net>)]
    default_pool_v6: Ipv6Net,
    /// IPv4 Service addresses in Default namespaces
    #[arg(long, env = "ATELLAR_SERVICE_POOL_V4", default_value = "10.96.0.0/12", value_parser = pool::<Ipv4Net>)]
    service_pool_v4: Ipv4Net,
    /// IPv6 Service addresses in Default namespaces
    #[arg(long, env = "ATELLAR_SERVICE_POOL_V6", default_value = "fd00:a7e1:2::/108", value_parser = pool::<Ipv6Net>)]
    service_pool_v6: Ipv6Net,
    /// node backbone addresses (IPv4, one /32 per node)
    #[arg(long, env = "ATELLAR_BACKBONE_POOL", default_value = "100.64.0.0/10", value_parser = pool::<Ipv4Net>)]
    backbone_pool: Ipv4Net,
}

impl Flags {
    fn check(&self) -> Result<()> {
        ensure!(!self.database_url.is_empty(), "--database-url is required");
        Ok(())
    }

    fn config(self) -> atellar_hub::Config {
        atellar_hub::Config {
            listen: self.listen,
            advertise: self.advertise,
            database_url: self.database_url,
            admin_token: self.admin_token,
            secret_keys: self.secret_key,
            sans: self.san,
            system_image: self.system_image,
            acme_directory: self.acme_directory,
            acme_email: self.acme_email,
            acme_ca: self.acme_ca,
            default_pool_v4: self.default_pool_v4,
            default_pool_v6: self.default_pool_v6,
            service_pool_v4: self.service_pool_v4,
            service_pool_v6: self.service_pool_v6,
            backbone_pool: self.backbone_pool,
        }
    }
}

fn secret_keys(s: &str) -> Result<SecretKeys> {
    names(s)?.iter().map(|key| BASE64_STANDARD.decode(key).map_err(|e| anyhow!("secret key: {e}"))).collect()
}

fn names(s: &str) -> Result<Names> {
    Ok(s.split(',').map(str::trim).filter(|name| !name.is_empty()).map(Into::into).collect())
}

fn pool<N: std::str::FromStr<Err = ipnet::AddrParseError>>(s: &str) -> Result<N> {
    s.parse().map_err(|e| anyhow!("address pool: {e}"))
}

/// The contents of an optional file.
pub fn read_file(path: &str) -> Result<Pem> {
    if path.is_empty() { Ok(Pem::new()) } else { Ok(std::fs::read(path)?) }
}

impl Command {
    pub async fn run(self, env: &mut Env<'_>) -> Result<()> {
        match self {
            Command::Run(flags) => {
                flags.check()?;
                run_role(|shutdown| atellar_hub::run(flags.config(), shutdown)).await
            }
            Command::Install(install) => {
                install.flags.check()?;
                let after = local_postgres(&install.flags.database_url)?;
                install.run(
                    env,
                    "hub",
                    "Atellar Hub",
                    after,
                    "next: atellar login --hub <this host>:7440 --token <admin token> --ca-cert-hash <ca=sha256:... from \"journalctl -u atellar-hub\" or /var/log/atellar/atellar-hub.log>",
                )
            }
        }
    }
}
