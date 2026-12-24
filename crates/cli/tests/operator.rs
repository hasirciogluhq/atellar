//! Runs the `atellar` binary against a Hub that knows one deployment.

use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use atellar_api::v1;
use atellar_pki::testing::Pki;
use atellar_pki::{Identity, Kind};
use connectrpc::{ConnectError, ErrorCode, Response, Router, handler_fn, streaming_handler_fn};
use futures::{StreamExt, stream};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

#[derive(Default)]
struct State {
    deployment: v1::Deployment,
    /// Updates to refuse as lost races.
    conflicts: usize,
    /// The credential of every WhoAmI.
    credentials: Vec<String>,
}

struct Hub {
    addr: String,
    ca_hash: String,
    state: Arc<Mutex<State>>,
    dir: TempDir,
    _server: AbortOnDropHandle<()>,
}

impl Hub {
    async fn start() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        {
            let mut s = state.lock().unwrap();
            let d = &mut s.deployment;
            let meta = d.meta.get_or_insert_default();
            (meta.name, meta.namespace) = ("api".into(), "web".into());
            for key in ["zone", "app", "team"] {
                meta.labels.insert(key.into(), "x".into());
            }
            (d.replicas, d.status.get_or_insert_default().revision) = (2, 7);
            d.template.get_or_insert_default().spec.get_or_insert_default().image = "nginx".into();
        }
        let pki = Pki::default();
        let key_pair = pki.key_pair(&Identity::new(Kind::Hub, "", "hub"));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let router = axum::Router::new().fallback_service(router(state.clone()).into_axum_service());
        let server = AbortOnDropHandle::new(tokio::spawn(async move {
            atellar_pki::serve(listener, router, &key_pair, CancellationToken::new()).await.unwrap();
        }));
        let ca_hash = pki.ca.hash().to_string();
        Self { addr, ca_hash, state, dir: tempfile::tempdir().unwrap(), _server: server }
    }

    fn config(&self) -> std::path::PathBuf {
        self.dir.path().join("new/config.json")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_atellar"));
        cmd.args(args).env("ATELLAR_CONFIG", self.config()).env("TZ", "Europe/Istanbul").env_remove("ATELLAR_CONTEXT");
        cmd.kill_on_drop(true);
        cmd
    }

    /// Standard output, or the error output of a failed command.
    async fn run(&self, args: &[&str]) -> Result<String, String> {
        let Output { status, stdout, stderr } = self.command(args).output().await.unwrap();
        let text = |b| String::from_utf8(b).unwrap();
        if status.success() {
            return Ok(text(stdout));
        }
        assert_eq!(status.code(), Some(1), "{args:?}");
        Err(text(stderr))
    }

    async fn login(&self, token: &str, name: &str) -> Result<String, String> {
        self.run(&["login", "--hub", &self.addr, "--token", token, "--ca-cert-hash", &self.ca_hash, "--name", name])
            .await
    }

    fn read_config(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.config()).unwrap()).unwrap()
    }
}

fn router(state: Arc<Mutex<State>>) -> Router {
    const DEPLOYMENTS: &str = "atellar.v1.DeploymentService";
    const API_KEYS: &str = "atellar.v1.ApiKeyService";
    let with = |state: &Arc<Mutex<State>>| state.clone();
    let (get, update, watch, who) = (with(&state), with(&state), with(&state), state);
    Router::new()
        .route(
            DEPLOYMENTS,
            "GetDeployment",
            handler_fn(move |_, req: v1::GetRequest| {
                let deployment = get.lock().unwrap().deployment.clone();
                async move {
                    if (&*req.namespace, &*req.name) != ("web", "api") {
                        return Err(ConnectError::not_found("not found"));
                    }
                    Response::ok(deployment)
                }
            }),
        )
        .route(
            DEPLOYMENTS,
            "UpdateDeployment",
            handler_fn(move |_, new: v1::Deployment| {
                let mut s = update.lock().unwrap();
                let lost = s.conflicts > 0;
                if lost {
                    s.conflicts -= 1;
                } else {
                    s.deployment = new.clone();
                }
                async move { if lost { Err(ConnectError::new(ErrorCode::Aborted, "conflict")) } else { Response::ok(new) } }
            }),
        )
        .route_server_stream(
            DEPLOYMENTS,
            "WatchDeployments",
            streaming_handler_fn(move |_, _: v1::WatchRequest| {
                let object = watch.lock().unwrap().deployment.clone();
                let event = |r#type: v1::EventType, object| v1::DeploymentEvent {
                    r#type: r#type.into(),
                    object,
                    ..Default::default()
                };
                let events = [
                    event(v1::EventType::Added, object.clone().into()),
                    event(v1::EventType::Synced, Default::default()),
                    event(v1::EventType::Deleted, object.into()),
                ];
                async move { Response::stream_ok(stream::iter(events.map(Ok)).chain(stream::pending())) }
            }),
        )
        .route_server_stream(
            "atellar.v1.ContainerService",
            "Logs",
            streaming_handler_fn(|_, req: v1::LogsRequest| async move {
                let line = |text: String| Ok(v1::LogLine { text, ..Default::default() });
                let end = Err(ConnectError::unavailable("node is gone"));
                let lines = vec![line(format!("{} {} {}", req.name, req.follow, req.tail)), line("two".into())];
                Response::stream_ok(stream::iter(lines).chain(stream::iter(req.follow.then_some(end))))
            }),
        )
        .route(
            API_KEYS,
            "WhoAmI",
            handler_fn(move |ctx, _: v1::WhoAmIRequest| {
                let credential = ctx.header("authorization").unwrap().to_str().unwrap().to_owned();
                let subject = credential.trim_start_matches("Bearer ").trim_end_matches("-renewed").to_owned();
                who.lock().unwrap().credentials.push(credential);
                async move {
                    if subject == "bad" {
                        return Err(ConnectError::unauthenticated("invalid credential"));
                    }
                    Response::ok(v1::WhoAmIResponse {
                        subject_type: v1::SubjectType::User.into(),
                        subject,
                        scopes: vec!["a:read".into(), "b:write".into()],
                        ..Default::default()
                    })
                }
            }),
        )
        .route(
            API_KEYS,
            "RenewApiKey",
            handler_fn(|ctx, _: v1::RenewApiKeyRequest| async move {
                let old = ctx.header("authorization").unwrap().to_str().unwrap().trim_start_matches("Bearer ");
                if old == "admin" {
                    return Err(ConnectError::new(ErrorCode::FailedPrecondition, "not an API key"));
                }
                Response::ok(v1::CreateApiKeyResponse { secret: format!("{old}-renewed"), ..Default::default() })
            }),
        )
}

#[tokio::test]
async fn login_and_contexts() {
    let hub = Hub::start().await;
    assert_eq!(hub.run(&["whoami"]).await.unwrap_err(), "error: no Hub selected; run `atellar login` first\n");
    assert_eq!(hub.run(&["login"]).await.unwrap_err(), "error: --hub, --token and --ca-cert-hash are required\n");
    assert_eq!(hub.login("bad", "x").await.unwrap_err(), "error: unauthenticated: invalid credential\n");
    let done = format!("logged in to {} as ops; context \"test\" selected\n", hub.addr);
    assert_eq!(hub.login("ops", "test").await.unwrap(), done);
    hub.login("dev", "").await.unwrap();
    assert_eq!(hub.run(&["whoami"]).await.unwrap(), "user/dev\nscopes: a:read, b:write\n");
    assert_eq!(hub.run(&["--context", "test", "whoami"]).await.unwrap(), "user/ops\nscopes: a:read, b:write\n");
    let by_env = hub.command(&["whoami"]).env("ATELLAR_CONTEXT", "test").output().await.unwrap();
    assert!(by_env.stdout.starts_with(b"user/ops\n"));

    hub.run(&["contexts", "use", "test"]).await.unwrap();
    assert_eq!(hub.run(&["contexts", "use", "nope"]).await.unwrap_err(), "error: no context \"nope\"\n");
    let addr = &hub.addr;
    let width = addr.len();
    assert_eq!(
        hub.run(&["contexts", "list"]).await.unwrap(),
        format!("CURRENT  {:width$}  HUB\n         {addr}  {addr}\n*        {:width$}  {addr}\n", "NAME", "test")
    );
    hub.run(&["contexts", "delete", "test"]).await.unwrap();
    assert_eq!(hub.read_config()["current"], "");
}

#[tokio::test]
async fn keeps_api_keys_and_their_file() {
    use std::os::unix::fs::PermissionsExt;
    let hub = Hub::start().await;
    let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
    for (token, renewed, want) in [
        // What the Go CLI writes, in local time.
        ("ops", json!("2020-01-02T03:04:05.123456789+03:00"), "ops-renewed"),
        // A context saved before there was a renewal time.
        ("dev", Value::Null, "dev-renewed"),
        // The admin token cannot be renewed.
        ("admin", json!("2020-01-02T03:04:05Z"), "admin"),
        ("new", json!("2999-01-01T00:00:00Z"), "new"),
    ] {
        hub.login(token, "test").await.unwrap();
        assert_eq!((mode(&hub.config()), mode(hub.config().parent().unwrap())), (0o600, 0o700));
        let mut config = hub.read_config();
        let context = config["contexts"]["test"].as_object_mut().unwrap();
        context.remove("renewed");
        if !renewed.is_null() {
            context.insert("renewed".into(), renewed.clone());
        }
        std::fs::write(hub.config(), config.to_string()).unwrap();
        for _ in 0..2 {
            hub.run(&["whoami"]).await.unwrap();
            assert_eq!(hub.state.lock().unwrap().credentials.pop().unwrap(), format!("Bearer {want}"));
        }
        let saved = &hub.read_config()["contexts"]["test"];
        assert_eq!(saved["token"], want);
        assert_eq!(saved.get("renewed") != Some(&renewed), token != "new");
    }
}

#[tokio::test]
async fn reads_and_updates_objects() {
    let hub = Hub::start().await;
    hub.login("ops", "test").await.unwrap();
    let get = hub.run(&["deployments", "get", "api", "-n", "web"]).await.unwrap();
    let labels: Vec<&str> = get.lines().filter(|l| l.contains(": \"x\"")).map(str::trim).collect();
    assert_eq!(labels, [r#""app": "x","#, r#""team": "x","#, r#""zone": "x""#]);
    assert!(get.contains("\n    \"revision\": \"7\"\n"), "{get}");
    assert_eq!(
        hub.run(&["deployments", "get", "nope", "-n", "web"]).await.unwrap_err(),
        "error: not_found: not found\n"
    );

    hub.state.lock().unwrap().conflicts = 2;
    assert_eq!(
        hub.run(&["deployments", "scale", "api", "3", "-n", "web"]).await.unwrap(),
        "NAMESPACE  NAME  READY  UPDATED  REVISION  CLUSTER  IMAGE  AGE\n\
         web        api   0/3    0        7                  nginx  \n"
    );
    let json = hub.run(&["-o", "json", "deployments", "set-image", "api", "nginx:2", "-n", "web"]).await.unwrap();
    assert_eq!(serde_json::from_str::<Value>(&json).unwrap()["template"]["spec"]["image"], "nginx:2");
}

#[tokio::test]
async fn follows_streams() {
    let hub = Hub::start().await;
    hub.login("ops", "test").await.unwrap();
    let logs = ["containers", "logs", "c1", "-n", "web", "--tail", "5"];
    assert_eq!(hub.run(&logs).await.unwrap(), "c1 false 5\ntwo\n");
    assert_eq!(hub.run(&[&logs[..], &["-f"]].concat()).await.unwrap_err(), "error: unavailable: node is gone\n");

    for signal in ["INT", "TERM"] {
        let watch = hub.command(&["deployments", "watch"]).stdout(Stdio::piped()).spawn().unwrap();
        let pid = watch.id().unwrap().to_string();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(Command::new("kill").args(["-s", signal, &pid]).status().await.unwrap().success());
        let output = tokio::time::timeout(Duration::from_secs(5), watch.wait_with_output()).await.unwrap().unwrap();
        assert!(output.status.success());
        // Every event is a table of its own, the first with the header.
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "EVENT  NAMESPACE  NAME  READY  UPDATED  REVISION  CLUSTER  IMAGE  AGE\n\
             ADDED  web        api   0/2    0        7                  nginx  \n\
             DELETED  web  api  0/2  0  7    nginx  \n"
        );
    }
}

#[tokio::test]
async fn usage_errors_and_help() {
    let hub = Hub::start().await;
    for (args, want) in [
        (&["bogus"][..], "unrecognized subcommand 'bogus'"),
        (&["nodes", "list", "-n", "web"], "unexpected argument '-n'"),
        (&["events", "get", "x"], "unrecognized subcommand 'get'"),
        (&["deployments", "create", "x"], "--image is required"),
        (&["deployments", "create", "x", "--replicas", "x"], "invalid value 'x' for '--replicas"),
        (&["namespaces", "create", "x", "--type", "public"], r#""public" is not one of default, private"#),
        (&["role-bindings", "create", "x"], "give exactly one of --user and --automation"),
    ] {
        let err = hub.run(args).await.unwrap_err();
        assert!(err.starts_with("error: ") && err.contains(want), "{args:?}: {err}");
    }
    for (args, want) in [
        (&[][..], "Run and operate Atellar"),
        (&["deployments"], "Manage deployments"),
        (&["deployments", "list", "--help"], "List deployments"),
        (&["--version"], "atellar version v"),
        (&["version"], "v"),
        (&["completion", "bash"], "_atellar()"),
    ] {
        // An exported context does not count as an argument.
        let output = hub.command(args).env("ATELLAR_CONTEXT", "x").output().await.unwrap();
        assert!(output.status.success() && String::from_utf8(output.stdout).unwrap().starts_with(want), "{args:?}");
    }
}
