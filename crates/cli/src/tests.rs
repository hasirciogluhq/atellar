use std::fs;
use std::os::unix::fs::PermissionsExt;

use super::*;
use atellar_host::testing::Machine;

/// Every command accepts its flags as given on no command line but its
/// required arguments, so no flag lacks the default `adapt` gives it.
#[test]
fn command_tree() {
    fn leaves(cmd: &clap::Command, path: Vec<String>) -> Vec<Vec<String>> {
        if !cmd.has_subcommands() {
            let required = cmd.get_positionals().filter(|a| a.is_required_set());
            let value = |a: &clap::Arg| {
                if ["replicas", "seconds"].contains(&a.get_id().as_str()) { "1" } else { "bash" }.to_owned()
            };
            return vec![[path, required.map(value).collect()].concat()];
        }
        let sub = |c: &clap::Command| leaves(c, [path.clone(), vec![c.get_name().to_owned()]].concat());
        cmd.get_subcommands().flat_map(sub).collect()
    }
    command().debug_assert();
    let all = leaves(&command(), vec!["atellar".into()]);
    assert!(all.len() > 90, "{}", all.len());
    for args in all {
        let line = args.join(" ");
        let matches = command().try_get_matches_from(args).unwrap_or_else(|e| panic!("{line}: {e}"));
        if Command::has_subcommand(matches.subcommand_name().unwrap()) {
            Command::from_arg_matches(&matches).map(drop).unwrap_or_else(|e| panic!("{line}: {e}"));
        }
    }
}

fn install(machine: &Machine, args: &[&str]) -> Result<String> {
    let mut out = Vec::new();
    let args = ["atellar"].iter().chain(args).map(OsString::from);
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    runtime.block_on(run(args, &mut out, machine.host(None)))?;
    Ok(String::from_utf8(out)?)
}

struct Case {
    name: &'static str,
    args: &'static [&'static str],
    systemd: bool,
    /// Credentials file created before the install.
    credentials: Option<&'static str>,
    /// The env file, commands and lines of the service, or the error.
    want: Result<(&'static str, &'static [&'static str]), &'static str>,
}

#[test]
fn install_commands() {
    let cases = [
        Case {
            name: "hub, systemd, local database",
            args: &[
                "hub",
                "install",
                "--database-url",
                "postgres://a:b@localhost/atellar?sslmode=disable&x=1",
                "--admin-token",
                "t\"$k",
                "--secret-key",
                "AAAA",
                "--san",
                "hub.example.com",
            ],
            systemd: true,
            credentials: None,
            want: Ok((
                "ATELLAR_ADMIN_TOKEN=\"t\\\"\\$k\"\nATELLAR_DATABASE_URL=\"postgres://a:b@localhost/atellar?sslmode=disable&x=1\"\nATELLAR_SAN=\"hub.example.com\"\nATELLAR_SECRET_KEY=\"AAAA\"\n",
                &[
                    "ExecStart=/usr/local/bin/atellar hub run",
                    "EnvironmentFile=/etc/atellar/hub.env",
                    "Requires=postgresql.service",
                ],
            )),
        },
        Case {
            name: "hub, openrc, remote database",
            args: &[
                "hub",
                "install",
                "--database-url",
                "host=db.internal dbname=atellar",
                "--backbone-pool",
                "100.80.0.0/12",
            ],
            systemd: false,
            credentials: None,
            want: Ok((
                "ATELLAR_BACKBONE_POOL=\"100.80.0.0/12\"\nATELLAR_DATABASE_URL=\"host=db.internal dbname=atellar\"\n",
                &["command_args=\"hub run\"", ". /etc/atellar/hub.env", "\tneed net \n"],
            )),
        },
        Case {
            name: "hub without database",
            args: &["hub", "install"],
            systemd: false,
            credentials: None,
            want: Err("--database-url is required"),
        },
        Case {
            name: "hub with a bad pool",
            args: &["hub", "install", "--database-url", "postgres:///a", "--default-pool-v4", "x"],
            systemd: false,
            credentials: None,
            want: Err("address pool"),
        },
        Case {
            name: "hub with a bad key",
            args: &["hub", "install", "--database-url", "postgres:///a", "--secret-key", "AAAA,?"],
            systemd: false,
            credentials: None,
            want: Err("secret key"),
        },
        Case {
            name: "manager, unix socket database",
            args: &[
                "manager",
                "install",
                "--advertise",
                "10.0.0.1:7441",
                "--database-url",
                "postgres:///atellar?host=/run/postgresql",
            ],
            systemd: true,
            credentials: Some("/etc/atellar/manager.json"),
            want: Ok((
                "ATELLAR_ADVERTISE=\"10.0.0.1:7441\"\nATELLAR_DATABASE_URL=\"postgres:///atellar?host=/run/postgresql\"\n",
                &["ExecStart=/usr/local/bin/atellar manager run", "After=network-online.target postgresql.service"],
            )),
        },
        Case {
            name: "manager, memory store",
            args: &["manager", "install", "--advertise", "10.0.0.1:7441"],
            systemd: true,
            credentials: Some("/etc/atellar/manager.json"),
            want: Ok(("ATELLAR_ADVERTISE=\"10.0.0.1:7441\"\n", &["After=network-online.target\n"])),
        },
        Case {
            name: "manager before join",
            args: &["manager", "install", "--advertise", "10.0.0.1:7441"],
            systemd: false,
            credentials: None,
            want: Err("run \"atellar manager join\" first"),
        },
        Case {
            name: "manager without advertise",
            args: &["manager", "install"],
            systemd: false,
            credentials: Some("/etc/atellar/manager.json"),
            want: Err("--advertise is required"),
        },
        #[cfg(target_os = "linux")]
        Case {
            name: "agent, openrc",
            args: &["agent", "install", "--credentials", "/etc/atellar/node.json"],
            systemd: false,
            credentials: Some("/etc/atellar/node.json"),
            want: Ok((
                "ATELLAR_CREDENTIALS=\"/etc/atellar/node.json\"\n",
                &["command_args=\"agent run\"", ". /etc/atellar/agent.env", "need net containerd"],
            )),
        },
        #[cfg(target_os = "linux")]
        Case {
            name: "agent before join",
            args: &["agent", "install"],
            systemd: false,
            credentials: None,
            want: Err("run \"atellar agent join\" first"),
        },
    ];
    for Case { name, args, systemd, credentials, want } in cases {
        let machine = Machine::new(systemd);
        let host = machine.host(None);
        if let Some(path) = credentials {
            host.write_file(path, b"{}", 0o600).unwrap();
        }
        let got = install(&machine, args);
        let (env_file, service_lines) = match want {
            Ok(want) => want,
            Err(want) => {
                let err = format!("{:#}", got.unwrap_err());
                assert!(err.contains(want), "{name}: {err}");
                assert!(machine.commands().is_empty(), "{name}: commands after a failed check");
                continue;
            }
        };
        assert!(got.unwrap().contains("installed and started\nnext: "), "{name}");
        let env_path = host.path(format!("/etc/atellar/{}.env", args[0]));
        assert_eq!(fs::read_to_string(&env_path).unwrap(), env_file, "{name}");
        assert_eq!(fs::metadata(env_path).unwrap().permissions().mode() & 0o777, 0o600, "{name}");
        let service = format!("atellar-{}", args[0]);
        let path =
            if systemd { format!("/etc/systemd/system/{service}.service") } else { format!("/etc/init.d/{service}") };
        let text = fs::read_to_string(host.path(path)).unwrap();
        for line in service_lines {
            assert!(text.contains(line), "{name}: {line:?} not in\n{text}");
        }
        assert!(machine.commands().last().unwrap().contains("restart"), "{name}");
    }
}

/// A shell sourcing the env file, as the OpenRC script does, gets the values
/// back unchanged.
#[cfg(target_os = "linux")]
#[test]
fn env_file_round_trip() {
    for value in
        ["plain", "a b", "q\"uote", "d$ollar", "back`tick", "back\\slash", "it's", "postgres://u:p@h/db?a=1&b=2", "-x"]
    {
        let machine = Machine::new(false);
        let host = machine.host(None);
        host.write_file("/etc/atellar/agent.json", b"{}", 0o600).unwrap();
        install(&machine, &["agent", "install", "--dns-domain", value]).unwrap();
        let script = ". \"$1\" && printf %s \"$ATELLAR_DNS_DOMAIN\"";
        let sourced = std::process::Command::new("sh")
            .args(["-c", script, "sh"])
            .arg(host.path("/etc/atellar/agent.env"))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(sourced.stdout).unwrap(), value);
    }
}
