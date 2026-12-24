//! What Atellar puts on a machine: files under `/etc` and the service of a role,
//! as a systemd unit or an OpenRC script, for the install commands; private
//! files for the roles.

use std::fs::{self, DirBuilder, File};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};

/// The single executable every service runs.
const BINARY: &str = "/usr/local/bin/atellar";
const LOG_DIR: &str = "/var/log/atellar";

type Run = Box<dyn Fn(&[&str]) -> Result<()> + Send + Sync>;

/// The machine the install commands change.
pub struct Host {
    root: PathBuf,
    run: Run,
}

impl Default for Host {
    fn default() -> Self {
        Self::new("/", run)
    }
}

/// One long-running role.
pub struct Service<'a> {
    /// Name of the unit or init script, e.g. atellar-agent.
    pub name: &'a str,
    pub description: &'a str,
    /// Arguments of the binary, e.g. `["agent", "run"]`.
    pub args: &'a [&'a str],
    /// File of `KEY="value"` lines read before start.
    pub env_file: &'a str,
    /// Services that must run first (containerd, postgresql).
    pub after: &'a [&'a str],
}

fn run(command: &[&str]) -> Result<()> {
    let line = command.join(" ");
    let out = Command::new(command[0]).args(&command[1..]).output().with_context(|| line.clone())?;
    let text = [out.stdout, out.stderr].concat();
    ensure!(out.status.success(), "{line}: {}: {}", String::from_utf8_lossy(&text).trim(), out.status);
    Ok(())
}

/// Replaces a file atomically; only its owner may read it, and directories
/// created for it.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let write = || {
        if let Some(dir) = path.parent() {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        let mut temporary = path.as_os_str().to_owned();
        temporary.push(".tmp");
        let mut file = File::options().write(true).create(true).truncate(true).mode(0o600).open(&temporary)?;
        file.write_all(data)?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    };
    write().with_context(|| path.display().to_string())
}

impl Host {
    /// A machine whose files are under `root` and whose commands go to `run`.
    pub fn new(root: impl Into<PathBuf>, run: impl Fn(&[&str]) -> Result<()> + Send + Sync + 'static) -> Self {
        Self { root: root.into(), run: Box::new(run) }
    }

    /// Maps a path into the root.
    pub fn path(&self, path: impl AsRef<Path>) -> PathBuf {
        let path = path.as_ref();
        if self.root == Path::new("/") { path.into() } else { self.root.join(path.strip_prefix("/").unwrap_or(path)) }
    }

    /// Creates parent directories and writes `data` with `mode`.
    pub fn write_file(&self, path: impl AsRef<Path>, data: &[u8], mode: u32) -> Result<()> {
        let path = self.path(path);
        let write = || {
            fs::create_dir_all(path.parent().unwrap_or(&path))?;
            fs::write(&path, data)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))
        };
        write().with_context(|| path.display().to_string())
    }

    /// Writes the service, enables it at boot and (re)starts it. A machine that
    /// did not boot with systemd uses OpenRC (Alpine, Gentoo).
    pub fn install(&self, s: &Service<'_>) -> Result<()> {
        if self.path("/run/systemd/system").exists() {
            self.write_file(format!("/etc/systemd/system/{}.service", s.name), s.unit().as_bytes(), 0o644)?;
            (self.run)(&["systemctl", "daemon-reload"])?;
            (self.run)(&["systemctl", "enable", s.name])?;
            (self.run)(&["systemctl", "restart", s.name])
        } else {
            self.write_file(format!("/etc/init.d/{}", s.name), s.openrc().as_bytes(), 0o755)?;
            (self.run)(&["rc-update", "add", s.name, "default"])?;
            (self.run)(&["rc-service", s.name, "restart"])
        }
    }
}

impl Service<'_> {
    fn unit(&self) -> String {
        let after: String = self.after.iter().map(|a| format!(" {a}.service")).collect();
        let requires: String = self.after.iter().map(|a| format!("Requires={a}.service\n")).collect();
        format!(
            "[Unit]\nDescription={}\nAfter=network-online.target{after}\nWants=network-online.target\n{requires}
[Service]\nType=simple\nEnvironmentFile={}\nExecStart={BINARY} {}\nRestart=always\nRestartSec=5\n
[Install]\nWantedBy=multi-user.target\n",
            self.description,
            self.env_file,
            self.args.join(" ")
        )
    }

    /// Supervised, so it restarts like systemd's `Restart=always`.
    fn openrc(&self) -> String {
        let Service { name, description, env_file, .. } = self;
        format!(
            "#!/sbin/openrc-run\ndescription=\"{description}\"\nsupervisor=supervise-daemon\nrespawn_delay=5\nrespawn_max=0
command=\"{BINARY}\"\ncommand_args=\"{}\"\noutput_log=\"{LOG_DIR}/{name}.log\"\nerror_log=\"{LOG_DIR}/{name}.log\"\n
start_pre() {{\n\tset -a\n\t. {env_file}\n\tset +a\n\tmkdir -p {LOG_DIR}\n}}\n
depend() {{\n\tneed net {}\n}}\n",
            self.args.join(" "),
            self.after.join(" ")
        )
    }
}

/// A machine in a temporary directory that records the commands instead of
/// running them.
#[cfg(feature = "testing")]
pub mod testing {
    use std::sync::{Arc, Mutex};

    use super::*;

    pub struct Machine {
        pub dir: tempfile::TempDir,
        commands: Arc<Mutex<Vec<String>>>,
    }

    impl Machine {
        pub fn new(systemd: bool) -> Self {
            let machine = Self { dir: tempfile::tempdir().unwrap(), commands: Arc::default() };
            if systemd {
                fs::create_dir_all(machine.dir.path().join("run/systemd/system")).unwrap();
            }
            machine
        }

        /// The host; the command starting with `fail` fails.
        pub fn host(&self, fail: Option<&'static str>) -> Host {
            let commands = self.commands.clone();
            Host::new(self.dir.path(), move |command| {
                commands.lock().unwrap().push(command.join(" "));
                ensure!(Some(command[0]) != fail, "{} failed", command[0]);
                Ok(())
            })
        }

        pub fn commands(&self) -> Vec<String> {
            self.commands.lock().unwrap().clone()
        }
    }
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use super::testing::Machine;
    use super::*;

    const AGENT: Service = Service {
        name: "atellar-agent",
        description: "Atellar node agent",
        args: &["agent", "run"],
        env_file: "/etc/atellar/agent.env",
        after: &["containerd"],
    };

    const UNIT: &str = "[Unit]
Description=Atellar node agent
After=network-online.target containerd.service
Wants=network-online.target
Requires=containerd.service

[Service]
Type=simple
EnvironmentFile=/etc/atellar/agent.env
ExecStart=/usr/local/bin/atellar agent run
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
";

    const OPENRC: &str = "#!/sbin/openrc-run
description=\"Atellar node agent\"
supervisor=supervise-daemon
respawn_delay=5
respawn_max=0
command=\"/usr/local/bin/atellar\"
command_args=\"agent run\"
output_log=\"/var/log/atellar/atellar-agent.log\"
error_log=\"/var/log/atellar/atellar-agent.log\"

start_pre() {
\tset -a
\t. /etc/atellar/agent.env
\tset +a
\tmkdir -p /var/log/atellar
}

depend() {
\tneed net containerd
}
";

    #[test]
    fn installs_services() {
        let systemctl =
            ["systemctl daemon-reload", "systemctl enable atellar-agent", "systemctl restart atellar-agent"];
        let rc = ["rc-update add atellar-agent default", "rc-service atellar-agent restart"];
        for (systemd, file, mode, text, commands) in [
            (true, "/etc/systemd/system/atellar-agent.service", 0o644, UNIT, &systemctl[..]),
            (false, "/etc/init.d/atellar-agent", 0o755, OPENRC, &rc[..]),
        ] {
            let machine = Machine::new(systemd);
            let host = machine.host(None);
            host.install(&AGENT).unwrap();
            assert_eq!(machine.commands(), commands);
            assert_eq!(fs::read_to_string(host.path(file)).unwrap(), text);
            assert_eq!(fs::metadata(host.path(file)).unwrap().permissions().mode() & 0o777, mode);
        }
    }

    #[test]
    fn stops_on_error() {
        let machine = Machine::new(false);
        assert!(machine.host(Some("rc-update")).install(&AGENT).is_err());
        assert_eq!(machine.commands().len(), 1);
    }

    #[test]
    fn reports_failed_commands() {
        run(&["true"]).unwrap();
        let err = run(&["sh", "-c", "echo why >&2; exit 3"]).unwrap_err().to_string();
        assert!(err.contains("why") && err.contains('3'), "{err}");
        assert!(run(&["/no/such/command"]).is_err());
    }

    #[test]
    fn private_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("etc/agent.json");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        for data in ["first", "2nd"] {
            write_private(&path, data.as_bytes()).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), data);
            assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700));
        }
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "no temporary file is left");
        assert!(write_private(&path.join("below a file"), b"").is_err());
    }
}
