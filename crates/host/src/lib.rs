//! The machine level steps of the install commands: files under /etc and the
//! service of a role, as a systemd unit or an OpenRC script depending on the
//! init system.

use std::fs::{self, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};

/// The single atellar executable every service runs.
const BINARY: &str = "/usr/local/bin/atellar";
const LOG_DIR: &str = "/var/log/atellar";

type Runner = dyn Fn(&str, &[&str]) -> Result<()> + Send + Sync;

/// The machine the install commands change. The default is this machine; tests
/// redirect the paths and the commands.
pub struct Host {
    /// Prefixes every path; empty for none.
    pub root: PathBuf,
    pub run: Box<Runner>,
}

/// One long-running atellar role.
#[derive(Clone, Debug)]
pub struct Service {
    /// Name of the unit or init script, e.g. `atellar-agent`.
    pub name: &'static str,
    pub description: &'static str,
    /// Arguments after the binary, e.g. `["agent", "run"]`.
    pub args: &'static [&'static str],
    /// Holds `KEY=value` lines read before start.
    pub env_file: String,
    /// Services that must run first (containerd, postgresql).
    pub after: Vec<&'static str>,
}

impl Default for Host {
    fn default() -> Self {
        Self { root: PathBuf::new(), run: Box::new(run) }
    }
}

fn run(name: &str, args: &[&str]) -> Result<()> {
    let command = || format!("{name} {}", args.join(" "));
    let out = Command::new(name).args(args).output().with_context(command)?;
    let text = [out.stdout, out.stderr].concat();
    ensure!(out.status.success(), "{}: {}: {}", command(), String::from_utf8_lossy(&text).trim(), out.status);
    Ok(())
}

impl Host {
    /// Maps an absolute path into `root`.
    pub fn path(&self, path: impl AsRef<Path>) -> PathBuf {
        let path = path.as_ref();
        if self.root.as_os_str().is_empty() {
            return path.to_owned();
        }
        self.root.join(path.strip_prefix("/").unwrap_or(path))
    }

    /// Creates the parent directories and writes `data` with `mode`.
    pub fn write_file(&self, path: impl AsRef<Path>, data: &[u8], mode: u32) -> Result<()> {
        let path = self.path(path);
        let write = || {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(mode).open(&path)?;
            // An existing file keeps its mode, and the umask limits a new one's.
            file.set_permissions(Permissions::from_mode(mode))?;
            file.write_all(data)
        };
        write().with_context(|| path.display().to_string())
    }

    /// Writes the service, enables it at boot and (re)starts it.
    pub fn install(&self, s: &Service) -> Result<()> {
        // Machines that do not boot with systemd run OpenRC (Alpine, Gentoo).
        if self.path("/run/systemd/system").exists() {
            self.write_file(format!("/etc/systemd/system/{}.service", s.name), s.unit().as_bytes(), 0o644)?;
            (self.run)("systemctl", &["daemon-reload"])?;
            (self.run)("systemctl", &["enable", s.name])?;
            return (self.run)("systemctl", &["restart", s.name]);
        }
        self.write_file(format!("/etc/init.d/{}", s.name), s.openrc().as_bytes(), 0o755)?;
        (self.run)("rc-update", &["add", s.name, "default"])?;
        (self.run)("rc-service", &[s.name, "restart"])
    }
}

impl Service {
    fn unit(&self) -> String {
        let after: String = self.after.iter().map(|a| format!(" {a}.service")).collect();
        let requires: String = self.after.iter().map(|a| format!("Requires={a}.service\n")).collect();
        format!(
            "[Unit]
Description={}
After=network-online.target{after}
Wants=network-online.target
{requires}
[Service]
Type=simple
EnvironmentFile={}
ExecStart={BINARY} {}
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
",
            self.description,
            self.env_file,
            self.args.join(" "),
        )
    }

    /// Supervised, so it restarts like systemd's `Restart=always`.
    fn openrc(&self) -> String {
        let log = format!("{LOG_DIR}/{}.log", self.name);
        format!(
            "#!/sbin/openrc-run
description={:?}
supervisor=supervise-daemon
respawn_delay=5
respawn_max=0
command={BINARY:?}
command_args={:?}
output_log={log:?}
error_log={log:?}

start_pre() {{
\tset -a
\t. {}
\tset +a
\tmkdir -p {LOG_DIR}
}}

depend() {{
\tneed net {}
}}
",
            self.description,
            self.args.join(" "),
            self.env_file,
            self.after.join(" "),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use anyhow::bail;
    use tempfile::TempDir;

    use super::*;

    type Calls = Arc<Mutex<Vec<String>>>;

    /// A host in a temporary directory that records commands; `fail` names one that fails.
    fn host(fail: &'static str) -> (TempDir, Host, Calls) {
        let dir = tempfile::tempdir().unwrap();
        let calls = Calls::default();
        let recorded = calls.clone();
        let run = move |name: &str, args: &[&str]| {
            recorded.lock().unwrap().push(format!("{name} {}", args.join(" ")));
            if name == fail { bail!("{name} failed") } else { Ok(()) }
        };
        let host = Host { root: dir.path().to_owned(), run: Box::new(run) };
        (dir, host, calls)
    }

    fn agent() -> Service {
        Service {
            name: "atellar-agent",
            description: "Atellar node agent",
            args: &["agent", "run"],
            env_file: "/etc/atellar/agent.env".to_owned(),
            after: vec!["containerd"],
        }
    }

    #[test]
    fn paths() {
        for (root, path, want) in [
            ("", "/etc/x", "/etc/x"),
            ("", "creds.json", "creds.json"),
            ("/tmp/r", "/etc/x", "/tmp/r/etc/x"),
            ("/tmp/r", "creds.json", "/tmp/r/creds.json"),
        ] {
            assert_eq!(Host { root: root.into(), ..Default::default() }.path(path), Path::new(want));
        }
    }

    #[test]
    fn writes_files() {
        let (dir, host, _) = host("");
        let path = dir.path().join("etc/atellar/x.env");
        for (data, mode) in [("A=1\nB=2\n", 0o666), ("A=1\n", 0o600)] {
            host.write_file("/etc/atellar/x.env", data.as_bytes(), mode).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), data);
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, mode);
        }
    }

    #[test]
    fn installs() {
        for (systemd, file, mode, calls, want) in [
            (
                true,
                "/etc/systemd/system/atellar-agent.service",
                0o644,
                &["systemctl daemon-reload", "systemctl enable atellar-agent", "systemctl restart atellar-agent"][..],
                include_str!("../testdata/atellar-agent.service"),
            ),
            (
                false,
                "/etc/init.d/atellar-agent",
                0o755,
                &["rc-update add atellar-agent default", "rc-service atellar-agent restart"],
                include_str!("../testdata/atellar-agent.openrc"),
            ),
        ] {
            let (_dir, host, recorded) = host("");
            if systemd {
                fs::create_dir_all(host.path("/run/systemd/system")).unwrap();
            }
            host.install(&agent()).unwrap();
            assert_eq!(*recorded.lock().unwrap(), calls);
            assert_eq!(fs::read_to_string(host.path(file)).unwrap(), want);
            assert_eq!(fs::metadata(host.path(file)).unwrap().permissions().mode() & 0o777, mode);
        }
    }

    #[test]
    fn install_stops_on_error() {
        let (_dir, host, calls) = host("rc-update");
        assert!(host.install(&agent()).is_err());
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn failed_commands_show_their_output() {
        let err = run("sh", &["-c", "echo out; echo err >&2; exit 3"]).unwrap_err().to_string();
        assert!(err.contains("out\nerr: exit status: 3"), "{err}");
        assert!(run("/nonexistent", &[]).is_err());
    }
}
