use anyhow::{Result, bail};
use clap::{Args, Subcommand};

use crate::init_logging;

#[derive(Subcommand)]
pub enum Command {
    /// Run the edge proxy (the ingress system DaemonSet runs this)
    #[command(long_about = "Run the edge proxy: HTTPS for every HTTP Ingress with certificates from
ACME (HTTP-01 or TLS-ALPN-01), HTTP to HTTPS redirects, and a listener for
every TCP Ingress. Requests reach backends in any cluster through origin
tunnels to their nodes. The Manager sets the
ATELLAR_MANAGER, ATELLAR_TOKEN, ATELLAR_CA, ATELLAR_NODE and
ATELLAR_BACKBONE_IP environment of the system DaemonSet's containers.")]
    Run(Flags),
}

/// An alias, so clap takes the file for one value.
type Pem = Vec<u8>;

#[derive(Args)]
#[expect(dead_code, reason = "read by the edge proxy, which `run` does not start yet")]
pub struct Flags {
    /// HTTP listen address: ACME HTTP-01 and redirects
    #[arg(long, env = "ATELLAR_INGRESS_HTTP", default_value = ":80")]
    http: String,
    /// HTTPS listen address
    #[arg(long, env = "ATELLAR_INGRESS_HTTPS", default_value = ":443")]
    https: String,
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
        let Command::Run(flags) = self;
        init_logging();
        run(flags).await
    }
}

/// The call into the ingress crate, which is still empty.
async fn run(_: Flags) -> Result<()> {
    bail!("this build does not contain the edge proxy yet")
}
