use anyhow::Result;
use atellar_dns::Config;
use atellar_stream::Workload;
use clap::Subcommand;

use crate::run_role;

#[derive(Subcommand)]
pub enum Command {
    /// Run the DNS server (the dns system DaemonSet runs this)
    #[command(long_about = "Run the namespace-aware DNS server on 169.254.1.53 and fd00:a7e1::53.
Names in the cluster domain resolve in the asking container's namespace;
other names go to the node's resolvers. The Manager sets the
ATELLAR_MANAGER, ATELLAR_TOKEN, ATELLAR_CA, ATELLAR_NODE and
ATELLAR_BACKBONE_IP environment of the system DaemonSet's containers.")]
    Run {
        /// cluster DNS domain
        #[arg(long, env = "ATELLAR_DNS_DOMAIN", default_value = "atellar.internal")]
        domain: String,
    },
}

impl Command {
    pub async fn run(self) -> Result<()> {
        let Command::Run { domain } = self;
        let config = Config { domain, pin_dir: atellar_datapath::PIN_DIR.into(), workload: Workload::from_env()? };
        run_role(|shutdown| atellar_dns::run(config, shutdown)).await
    }
}
