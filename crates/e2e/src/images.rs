//! The images of a topology, built with the Dockerfile. Every role has its own
//! binary, so implementations and versions can be mixed role by role.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Args;
use futures::future::try_join_all;
use tokio::process::Command;

use crate::process::check;

/// The Linux binaries of the roles. A role without one is built from source.
#[derive(Args)]
pub struct Binaries {
    /// prebuilt Linux binary of every role that has no own flag
    #[arg(long, value_name = "PATH")]
    binary: Option<PathBuf>,
    /// binary of the Hub, and of the operator CLI that the checks use
    #[arg(long, value_name = "PATH")]
    hub: Option<PathBuf>,
    /// binary of the Managers
    #[arg(long, value_name = "PATH")]
    manager: Option<PathBuf>,
    /// binary of the agents
    #[arg(long, value_name = "PATH")]
    agent: Option<PathBuf>,
    /// binary of the system image (DNS and ingress DaemonSets)
    #[arg(long, value_name = "PATH")]
    system: Option<PathBuf>,
}

/// The image names of the topology that `tag` stands for.
pub struct Images {
    pub hub: String,
    pub manager: String,
    pub agent: String,
    pub system: String,
}

impl Images {
    pub fn new(tag: &str) -> Self {
        Self {
            hub: format!("atellar-hub:{tag}"),
            manager: format!("atellar-manager:{tag}"),
            agent: format!("atellar-agent:{tag}"),
            system: format!("atellar:{tag}"),
        }
    }

    /// The name under which the nodes pull the system image.
    pub fn system_name(&self) -> String {
        format!("docker.io/library/{}", self.system)
    }

    /// Builds all images. The agent's is the `agent_target` stage of the
    /// Dockerfile, the others are release images.
    pub async fn build(&self, dir: &Path, binaries: &Binaries, agent_target: &str, platform: &str) -> Result<()> {
        let roles = [
            (&self.hub, &binaries.hub, "release"),
            (&self.manager, &binaries.manager, "release"),
            (&self.agent, &binaries.agent, agent_target),
            (&self.system, &binaries.system, "release"),
        ];
        try_join_all(roles.map(async |(image, binary, target)| {
            let mut build = Command::new("docker");
            // The host's network: a build must not depend on Docker's own route out.
            build.args(["build", "-q", "--network", "host", "--platform", platform, "--target", target, "-t", image]);
            if let Some(path) = binary.as_ref().or(binaries.binary.as_ref()) {
                let content = std::fs::read(path).with_context(|| path.display().to_string())?;
                let context = dir.join("binaries").join(image.replace(':', "-"));
                std::fs::create_dir_all(&context)?;
                std::fs::write(context.join("atellar"), &content)?;
                build.arg("--build-context").arg(format!("binary={}", context.display()));
                if needs_glibc(&content) {
                    build.args(["--build-arg", "BASE=ubuntu:24.04"]);
                }
            }
            check(build.arg(".")).await?;
            println!("built {image}");
            Ok(())
        }))
        .await
        .map(drop)
    }
}

/// Whether an executable names glibc's loader as its interpreter, which linkers
/// place right behind the ELF headers.
fn needs_glibc(elf: &[u8]) -> bool {
    elf[..elf.len().min(4096)].windows(9).any(|w| w == b"/ld-linux")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn this_test_needs_glibc() {
        let own = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        assert!(needs_glibc(&own));
        assert!(!needs_glibc(b"\x7fELF static"));
    }
}
