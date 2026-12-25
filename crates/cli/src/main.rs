//! The `atellar` command line. One binary covers every role: running the Hub,
//! a Manager, the node agent and the system workloads, and operating
//! everything through the Hub API.

#[cfg(target_os = "linux")]
mod access_grants;
mod agent;
mod clusters;
mod configs;
mod containers;
mod contexts;
mod cronjobs;
mod custom_kinds;
mod daemonsets;
mod deployments;
#[cfg(target_os = "linux")]
mod dns;
mod flows;
mod hub;
mod identity;
#[cfg(target_os = "linux")]
mod ingress;
mod ingresses;
mod install;
mod jobs;
mod kinds;
mod manager;
mod namespaces;
mod network_policies;
mod nodes;
mod objects;
mod print;
mod secrets;
mod services;
mod spec;
mod topology;

use std::ffi::OsString;
use std::future::Future;
use std::io::{self, Write};
use std::process::ExitCode;

use anyhow::Result;
use atellar_client::Client;
use clap::error::ErrorKind;
use clap::{ArgAction, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;

use atellar_host::Host;

/// The version of this build, written like its release tag.
const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// Run and operate Atellar
#[derive(Parser)]
#[command(name = "atellar", version = concat!("version v", env!("CARGO_PKG_VERSION")), disable_version_flag = true)]
struct Globals {
    // The variable is read in `run`: clap would count it as an argument and not
    // show the help of a command without a subcommand.
    /// saved Hub to use (ATELLAR_CONTEXT)
    #[arg(long, global = true)]
    context: String,
    /// output format
    #[arg(short, long, global = true, value_enum, default_value_t = Output::Table)]
    output: Output,
    /// print the version
    #[arg(short, long, action = ArgAction::Version)]
    version: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Output {
    Table,
    Json,
}

// Not a doc comment, which clap would show in the help.
// The commands that are not API kinds; those come from `kinds::commands`.
#[derive(Subcommand)]
enum Command {
    /// Run and install the Hub
    #[command(subcommand)]
    Hub(hub::Command),
    /// Join, install and run a cluster's Manager
    #[command(subcommand)]
    Manager(manager::Command),
    /// Join, install and run a node's agent
    #[cfg(target_os = "linux")]
    #[command(subcommand)]
    Agent(agent::Command),
    /// Run the node DNS server
    #[cfg(target_os = "linux")]
    #[command(subcommand)]
    Dns(dns::Command),
    /// Run the edge proxy
    #[cfg(target_os = "linux")]
    #[command(subcommand)]
    Ingress(ingress::Command),
    /// Print the version
    Version,
    /// Generate the autocompletion script for a shell
    Completion {
        shell: clap_complete::Shell,
    },
    Login(contexts::Login),
    /// List and select saved Hubs
    #[command(subcommand)]
    Contexts(contexts::Command),
    /// Show who the current API key belongs to
    Whoami,
    /// Show recent network flows and drops, or follow them with --watch
    Flows(flows::Flows),
    /// Show the most recent writes to the Hub
    Audit(flows::Audit),
    #[command(flatten)]
    Objects(objects::Command),
}

/// What every command of one invocation shares.
struct Env<'a> {
    out: &'a mut dyn Write,
    /// Where machine level files go.
    host: Host,
    context: String,
    output: Output,
    /// Made on first use, see [`Env::hub`].
    hub: Option<Client>,
}

fn command() -> clap::Command {
    adapt(Command::augment_subcommands(Globals::command()).subcommands(kinds::commands()))
}

/// The flag rules of the whole tree: a flag without a default that is not
/// given is empty, a value may start with a hyphen (`--args -c`), and a switch
/// also takes `=true` or `=false`.
fn adapt(mut cmd: clap::Command) -> clap::Command {
    if cmd.has_subcommands() {
        cmd = cmd.subcommand_required(true).arg_required_else_help(true);
    }
    cmd.mut_args(|a| match a.get_action() {
        _ if a.is_positional() => a,
        ArgAction::SetTrue => {
            let a =
                if a.get_default_values().is_empty() { a.default_value("false").hide_default_value(true) } else { a };
            a.action(ArgAction::Set)
                .value_parser(clap::builder::BoolishValueParser::new())
                .value_name("BOOL")
                .hide_possible_values(true)
                .num_args(0..=1)
                .require_equals(true)
                .default_missing_value("true")
        }
        ArgAction::Set | ArgAction::Append => {
            let a = a.allow_hyphen_values(true).hide_env_values(true);
            if a.is_required_set() { a.required(false).default_value("").hide_default_value(true) } else { a }
        }
        _ => a,
    })
    .mut_subcommands(adapt)
}

/// Runs one command line.
async fn run(args: impl IntoIterator<Item = OsString>, out: &mut dyn Write, host: Host) -> Result<()> {
    let matches = command().args_override_self(true).try_get_matches_from(args)?;
    let globals = Globals::from_arg_matches(&matches)?;
    let context = Some(globals.context).filter(|c| !c.is_empty()).or_else(|| std::env::var("ATELLAR_CONTEXT").ok());
    let env = &mut Env { out, host, context: context.unwrap_or_default(), output: globals.output, hub: None };
    let (name, sub) = matches.subcommand().expect("a subcommand is required");
    if !Command::has_subcommand(name) {
        return kinds::run(env, name, sub).await;
    }
    match Command::from_arg_matches(&matches)? {
        Command::Hub(c) => c.run(env).await,
        Command::Manager(c) => c.run(env).await,
        #[cfg(target_os = "linux")]
        Command::Agent(c) => c.run(env).await,
        #[cfg(target_os = "linux")]
        Command::Dns(c) => c.run().await,
        #[cfg(target_os = "linux")]
        Command::Ingress(c) => c.run().await,
        Command::Version => Ok(writeln!(env.out, "{VERSION}")?),
        Command::Completion { shell } => {
            clap_complete::generate(shell, &mut command(), "atellar", env.out);
            Ok(())
        }
        Command::Login(c) => c.run(env).await,
        Command::Contexts(c) => c.run(env),
        Command::Whoami => identity::whoami(env).await,
        Command::Flows(c) => c.run(env).await,
        Command::Audit(c) => c.run(env).await,
        Command::Objects(c) => c.run(env).await,
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let Err(err) = run(std::env::args_os(), &mut io::stdout(), Host::default()).await else {
        return ExitCode::SUCCESS;
    };
    if let Some(e) = err.downcast_ref::<clap::Error>() {
        let help = e.kind() == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand;
        if help {
            print!("{}", e.render());
        } else {
            let _ = e.print();
        }
        return if help || !e.use_stderr() { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    // Like any filter, end silently when the reader of the output is gone.
    if err.downcast_ref::<io::Error>().is_none_or(|e| e.kind() != io::ErrorKind::BrokenPipe) {
        eprintln!("error: {err:#}");
    }
    ExitCode::FAILURE
}

/// Runs a command that follows a stream; SIGINT and SIGTERM end it cleanly.
async fn until_stopped(command: impl Future<Output = Result<()>>) -> Result<()> {
    tokio::select! {
        r = command => r,
        r = stopped() => r,
    }
}

/// Runs a role, which shuts down at SIGINT or SIGTERM through its token.
async fn run_role<F: Future<Output = Result<()>>>(role: impl FnOnce(CancellationToken) -> F) -> Result<()> {
    init_logging();
    let shutdown = CancellationToken::new();
    let mut role = std::pin::pin!(role(shutdown.clone()));
    tokio::select! {
        r = &mut role => return r,
        r = stopped() => r?,
    }
    shutdown.cancel();
    role.await
}

/// Waits for SIGINT or SIGTERM.
async fn stopped() -> Result<()> {
    let (mut int, mut term) = (signal(SignalKind::interrupt())?, signal(SignalKind::terminate())?);
    tokio::select! {
        _ = int.recv() => {}
        _ = term.recv() => {}
    }
    Ok(())
}

/// Logs of the role commands go to stderr, at `RUST_LOG` or info.
fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(io::stderr).init();
}

#[cfg(test)]
mod tests;
