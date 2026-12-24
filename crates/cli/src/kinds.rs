use anyhow::Result;
use atellar_api::v1;
use atellar_client::Client;
use clap::{Arg, ArgMatches, Args, Command, Subcommand};
use connectrpc::{ConnectError, ErrorCode};
use serde::Serialize;

use crate::print::{Table, enum_name};
use crate::{Env, until_stopped};

/// One API kind as a CLI noun; [`kind!`] implements it.
pub trait Kind: Serialize + Default + 'static {
    const NOUN: &'static str;
    const NAMESPACED: bool;
    /// The standard verbs its service has.
    const VERBS: &'static [&'static str];
    const COLUMNS: &'static [&'static str];
    /// The kind's own commands (create, scale, ...).
    type Verb: Verb;

    fn row(&self) -> Vec<String>;
    fn meta_mut(&mut self) -> &mut v1::Meta;

    async fn list(hub: &Client, req: v1::ListRequest) -> Result<Vec<Self>, ConnectError>;
    async fn watch(
        hub: &Client,
        req: v1::WatchRequest,
        on_change: impl FnMut(v1::EventType, Self) -> Result<()>,
    ) -> Result<()>;
    async fn get(_: &Client, _: v1::GetRequest) -> Result<Self, ConnectError> {
        Err(ConnectError::unimplemented(Self::NOUN))
    }
    async fn update(_: &Client, _: Self) -> Result<Self, ConnectError> {
        Err(ConnectError::unimplemented(Self::NOUN))
    }
    async fn delete(_: &Client, _: v1::DeleteRequest) -> Result<(), ConnectError> {
        Err(ConnectError::unimplemented(Self::NOUN))
    }
}

/// The own commands of a kind.
pub trait Verb: Subcommand {
    async fn run(self, env: &mut Env<'_>) -> Result<()>;
}

/// A kind with only standard verbs.
impl Verb for std::convert::Infallible {
    async fn run(self, _: &mut Env<'_>) -> Result<()> {
        match self {}
    }
}

/// Declares a kind: its message, noun, own verbs, client methods and table
/// columns. `namespaced` before the noun gives its verbs `-n`.
macro_rules! kind {
    (@namespaced) => { false };
    (@namespaced namespaced) => { true };
    (@verb $name:literal $method:ident) => { $name };
    ($msg:ident: $($namespaced:ident)? $noun:literal, $verb:ty, $client:ident {
        $list:ident, $watch:ident
        $(, get $get:ident)? $(, update $update:ident)? $(, delete $delete:ident)?
    }, |$o:ident| { $($column:literal: $value:expr),* $(,)? }) => {
        impl $crate::kinds::Kind for ::atellar_api::v1::$msg {
            const NOUN: &'static str = $noun;
            const NAMESPACED: bool = $crate::kinds::kind!(@namespaced $($namespaced)?);
            const VERBS: &'static [&'static str] = &[
                "list",
                $($crate::kinds::kind!(@verb "get" $get),)?
                "watch",
                $($crate::kinds::kind!(@verb "delete" $delete),)?
            ];
            const COLUMNS: &'static [&'static str] = &[$($column),*];
            type Verb = $verb;

            fn row(&self) -> Vec<String> {
                let $o = self;
                vec![$($value.to_string()),*]
            }

            fn meta_mut(&mut self) -> &mut ::atellar_api::v1::Meta {
                self.meta.get_or_insert_default()
            }

            async fn list(
                hub: &::atellar_client::Client,
                req: ::atellar_api::v1::ListRequest,
            ) -> Result<Vec<Self>, ::connectrpc::ConnectError> {
                Ok(hub.$client.$list(req).await?.into_owned().items)
            }

            async fn watch(
                hub: &::atellar_client::Client,
                req: ::atellar_api::v1::WatchRequest,
                mut on_change: impl FnMut(::atellar_api::v1::EventType, Self) -> ::anyhow::Result<()>,
            ) -> ::anyhow::Result<()> {
                let mut stream = hub.$client.$watch(req).await?;
                while let Some(event) = stream.message().await? {
                    let event = event.to_owned_message();
                    on_change(event.r#type.as_known().unwrap_or_default(), event.object.into_option().unwrap_or_default())?;
                }
                Ok(())
            }

            $(async fn get(
                hub: &::atellar_client::Client,
                req: ::atellar_api::v1::GetRequest,
            ) -> Result<Self, ::connectrpc::ConnectError> {
                Ok(hub.$client.$get(req).await?.into_owned())
            })?

            $(async fn update(
                hub: &::atellar_client::Client,
                object: Self,
            ) -> Result<Self, ::connectrpc::ConnectError> {
                Ok(hub.$client.$update(object).await?.into_owned())
            })?

            $(async fn delete(
                hub: &::atellar_client::Client,
                req: ::atellar_api::v1::DeleteRequest,
            ) -> Result<(), ::connectrpc::ConnectError> {
                hub.$client.$delete(req).await.map(drop)
            })?
        }
    };
}
pub(crate) use kind;

/// The API kinds offered as nouns, in help order.
macro_rules! nouns {
    ($($kind:ident),* $(,)?) => {
        pub fn commands() -> Vec<Command> {
            vec![$(noun::<v1::$kind>()),*]
        }

        /// Runs the noun `name` with its matches.
        pub async fn run(env: &mut Env<'_>, name: &str, matches: &ArgMatches) -> Result<()> {
            match name {
                $(<v1::$kind as Kind>::NOUN => run_verb::<v1::$kind>(env, matches).await,)*
                _ => unreachable!("clap accepts only known commands"),
            }
        }
    };
}

nouns!(
    Namespace,
    Cluster,
    Node,
    Container,
    Deployment,
    DaemonSet,
    Job,
    CronJob,
    Service,
    Ingress,
    NetworkPolicy,
    Config,
    Secret,
    Segment,
    Path,
    Event,
    User,
    Role,
    RoleBinding,
    ApiKey,
    JoinToken,
);

/// `-n` of the own verbs of namespaced kinds.
#[derive(Args)]
pub struct Namespace {
    /// namespace
    #[arg(short, long)]
    pub namespace: String,
}

impl Namespace {
    pub fn meta(self, name: String) -> v1::Meta {
        v1::Meta { name, namespace: self.namespace, ..Default::default() }
    }
}

fn noun<K: Kind>() -> Command {
    let verbs = K::VERBS.iter().map(|&verb| {
        let name = Arg::new("name").value_name("NAME").required(true);
        let selector =
            Arg::new("selector").short('l').long("selector").required(true).help("label selector (k=v,k2=v2)");
        let (about, arg) = match verb {
            "list" => (format!("List {}", K::NOUN), selector),
            "get" => (format!("Show one of the {}", K::NOUN), name),
            "watch" => (format!("Watch {} change", K::NOUN), selector),
            _ => (format!("Delete {}", K::NOUN), name.num_args(1..)),
        };
        let cmd = Command::new(verb).arg(arg);
        let cmd = if K::NAMESPACED { Namespace::augment_args(cmd) } else { cmd };
        cmd.about(about)
    });
    let cmd = Command::new(K::NOUN).about(format!("Manage {}", K::NOUN.replace('-', " "))).subcommands(verbs);
    K::Verb::augment_subcommands(cmd)
}

async fn run_verb<K: Kind>(env: &mut Env<'_>, matches: &ArgMatches) -> Result<()> {
    let (verb, args) = matches.subcommand().expect("a verb is required");
    if !K::VERBS.contains(&verb) {
        return <K::Verb as clap::FromArgMatches>::from_arg_matches(matches)?.run(env).await;
    }
    let arg = |id| args.try_get_one::<String>(id).ok().flatten().cloned().unwrap_or_default();
    let hub = env.hub().await?;
    match verb {
        "list" => {
            let req =
                v1::ListRequest { namespace: arg("namespace"), label_selector: arg("selector"), ..Default::default() };
            env.print(&K::list(&hub, req).await?)
        }
        "get" => {
            let req = v1::GetRequest { namespace: arg("namespace"), name: arg("name"), ..Default::default() };
            env.print_json(&K::get(&hub, req).await?)
        }
        "watch" => {
            let req =
                v1::WatchRequest { namespace: arg("namespace"), label_selector: arg("selector"), ..Default::default() };
            until_stopped(watch::<K>(env, &hub, req)).await
        }
        _ => {
            for name in args.get_many::<String>("name").expect("required") {
                let req = v1::DeleteRequest { namespace: arg("namespace"), name: name.clone(), ..Default::default() };
                K::delete(&hub, req).await?;
                writeln!(env.out, "{name} deleted")?;
            }
            Ok(())
        }
    }
}

/// Prints the current objects, then every change.
async fn watch<K: Kind>(env: &mut Env<'_>, hub: &Client, req: v1::WatchRequest) -> Result<()> {
    let mut table = Table::new(&[&["EVENT"], K::COLUMNS].concat());
    K::watch(hub, req, |event, object| {
        if event == v1::EventType::Synced {
            return Ok(());
        }
        let mut row = vec![enum_name(event.into()).to_uppercase()];
        row.extend(object.row());
        table.row(row);
        Ok(table.flush(env.out)?)
    })
    .await
}

impl Env<'_> {
    /// Reads, changes and writes an object; a write that lost a race with
    /// another writer (status updates are frequent) starts over.
    pub async fn update<K: Kind>(
        &mut self,
        namespace: &str,
        name: &str,
        change: impl Fn(&mut K) -> Result<()>,
    ) -> Result<()> {
        let hub = self.hub().await?;
        loop {
            let req = v1::GetRequest { namespace: namespace.into(), name: name.into(), ..Default::default() };
            let mut object = K::get(&hub, req).await?;
            change(&mut object)?;
            match K::update(&hub, object).await {
                Err(e) if e.code == ErrorCode::Aborted => {}
                updated => return self.print(&[updated?]),
            }
        }
    }
}
