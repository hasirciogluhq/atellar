use anyhow::Result;
use atellar_ingress::{AcmeConfig, Config};
use atellar_stream::Workload;
use clap::{Args, Subcommand};

use crate::run_role;

#[derive(Subcommand)]
pub enum Command {
    /// Run the edge proxy (the ingress system DaemonSet runs this)
    #[command(long_about = "Run the edge proxy: HTTPS for every HTTP Ingress with certificates from
ACME (HTTP-01 or TLS-ALPN-01) or a Secret, HTTP to HTTPS redirects, and a
listener for every public TCP port. Requests reach backends in any cluster through origin
tunnels to their nodes. The Manager sets the
ATELLAR_MANAGER, ATELLAR_TOKEN, ATELLAR_CA, ATELLAR_NODE and
ATELLAR_BACKBONE_IP environment of the system DaemonSet's containers.")]
    Run(Flags),
}

/// An alias, so clap takes the file for one value.
type Pem = Vec<u8>;

#[derive(Args)]
pub struct Flags {
    /// HTTP listen address: ACME HTTP-01 and redirects
    #[arg(long, env = "ATELLAR_INGRESS_HTTP", default_value = ":80")]
    http: String,
    /// HTTPS listen address
    #[arg(long, env = "ATELLAR_INGRESS_HTTPS", default_value = ":443")]
    https: String,
    /// address of the Prometheus metrics; empty means port 7475 of the node's backbone address
    #[arg(long, env = "ATELLAR_INGRESS_METRICS")]
    metrics: String,
    /// ACME directory URL
    #[arg(long, env = "ATELLAR_ACME_DIRECTORY", default_value = "https://acme-v02.api.letsencrypt.org/directory")]
    acme_directory: String,
    /// contact email of the ACME account
    #[arg(long, env = "ATELLAR_ACME_EMAIL")]
    acme_email: String,
    /// PEM file of the CA to trust for the ACME server instead of the system roots
    #[arg(long, env = "ATELLAR_ACME_CA", value_parser = crate::hub::read_file)]
    acme_ca: Pem,
}

impl Command {
    pub async fn run(self) -> Result<()> {
        let Command::Run(Flags { http, https, metrics, acme_directory, acme_email, acme_ca }) = self;
        let acme = AcmeConfig { directory: acme_directory, email: acme_email, ca_pem: acme_ca };
        let config = Config { http, https, metrics, acme, workload: Workload::from_env()? };
        run_role(|shutdown| atellar_ingress::run(config, shutdown)).await
    }
}
