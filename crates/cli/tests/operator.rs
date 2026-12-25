//! Runs the `atellar` binary against a Hub that knows one deployment, and
//! against a real one with a Manager.

use std::ops::Deref;
use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use atellar_api::v1;
use atellar_client::Client;
use atellar_hub::testing::{ADMIN_TOKEN, TestHub};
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

/// An operator's machine and the Hub it logs in to.
struct Operator {
    addr: String,
    ca_hash: String,
    dir: TempDir,
}

struct Hub {
    operator: Operator,
    state: Arc<Mutex<State>>,
    _server: AbortOnDropHandle<()>,
}

impl Deref for Hub {
    type Target = Operator;

    fn deref(&self) -> &Operator {
        &self.operator
    }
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
        Self { operator: Operator::new(addr, pki.ca.hash().to_string()), state, _server: server }
    }
}

impl Operator {
    fn new(addr: String, ca_hash: String) -> Self {
        Self { addr, ca_hash, dir: tempfile::tempdir().unwrap() }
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

    /// Runs `command` and looks for `want` in its output or error.
    async fn check(&self, command: &str, want: Result<&str, &str>) {
        let output = self.run(&command.split_whitespace().collect::<Vec<_>>()).await;
        let matches = match (&output, want) {
            (Ok(output), Ok(want)) | (Err(output), Err(want)) => output.contains(want),
            _ => false,
        };
        assert!(matches, "{command}: {output:?}, want {want:?}");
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
        // A context saved by version 1, in local time.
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
        "NAMESPACE  NAME  READY  UPDATED  REVISION  ROLLOUT  CLUSTER  PUBLIC  PORTS  IMAGE  AGE\n\
         web        api   0/3    0        7                                          nginx  \n"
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
            "EVENT  NAMESPACE  NAME  READY  UPDATED  REVISION  ROLLOUT  CLUSTER  PUBLIC  PORTS  IMAGE  AGE\n\
             ADDED  web        api   0/2    0        7                                          nginx  \n\
             DELETED  web  api  0/2  0  7          nginx  \n"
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
        (&["secrets"], "Manage secrets"),
        (&["--version"], "atellar version v"),
        (&["version"], "v"),
        (&["completion", "bash"], "_atellar()"),
    ] {
        // An exported context does not count as an argument.
        let output = hub.command(args).env("ATELLAR_CONTEXT", "x").output().await.unwrap();
        assert!(output.status.success() && String::from_utf8(output.stdout).unwrap().starts_with(want), "{args:?}");
    }
}

/// From an empty Hub to a cluster with workloads, with the commands of the
/// documentation.
#[tokio::test]
async fn operates_a_cluster() {
    let hub = TestHub::start().await;
    let addr = hub.addr.to_string();
    let client = Client::new(&addr, ADMIN_TOKEN, hub.hub.ca_pem()).unwrap();
    let kind = v1::JoinTokenKind::Manager.into();
    let join_token = v1::JoinToken { kind, cluster: "eu".into(), ..Default::default() }.into();
    let request = v1::CreateJoinTokenRequest { join_token, ..Default::default() };
    let token = client.join_tokens.create_join_token(request).await.unwrap().into_owned();
    let operator = Operator::new(addr.clone(), token.ca_cert_hash);
    operator.login(ADMIN_TOKEN, "test").await.unwrap();

    let created = operator.run(&["join-tokens", "create", "--kind", "manager", "--cluster", "eu"]).await.unwrap();
    // atellar manager join --hub <hub> --token <token> --ca-cert-hash <hash>
    let words: Vec<&str> = created.split_whitespace().collect();
    let credentials = operator.dir.path().join("manager.json");
    let credentials = credentials.to_str().unwrap();
    let join = ["manager", "join", "--hub", &addr, "--token", words[6], "--ca-cert-hash", words[8]];
    operator.run(&[&join[..], &["--credentials", credentials]].concat()).await.unwrap();
    // The Manager needs its address before it listens.
    let free = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().to_string();
    let run = ["manager", "run", "--listen", &free, "--advertise", &free, "--credentials", credentials];
    let mut manager = operator.command(&run).stderr(Stdio::null()).spawn().unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !operator.run(&["clusters", "list"]).await.unwrap().contains("eu    yes") {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the Manager did not connect");

    let deployment = "deployments create api -n web --image nginx --replicas 2 --cpu 250m --memory 64Mi --env A=1 \
                      --env-config MODE=app/mode --env-from config/app --role viewer --readiness-probe http:80/healthz";
    for (command, want) in [
        ("whoami", Ok("admin")),
        ("contexts list", Ok("*  ")),
        ("namespaces create web --label team=a", Ok("web")),
        ("namespaces create bad --type public", Err(r#""public" is not one of default, private"#)),
        ("namespaces list -l team=a", Ok("default")),
        ("configs set app -n web mode=prod", Ok("app")),
        (deployment, Ok("0/2")),
        ("deployments scale api 3 -n web", Ok("0/3")),
        ("deployments set-image api nginx:1.27 -n web", Ok("nginx:1.27")),
        ("deployments get api -n web", Ok(r#""250""#)),
        ("-o json deployments list -n web", Ok(r#""nginx:1.27""#)),
        ("services create api -n web --selector app=api --port http:80:8080", Ok("80:8080/tcp")),
        (
            "ingresses create web -n web --host a.com --service api --service-port 80",
            Ok("http      a.com  /     0     api:80"),
        ),
        (
            "ingresses create shop -n web --host b.com --host *.b.com --path /api=api:80 --path /=web:80 --tls-secret cert",
            Ok("b.com,*.b.com  /api,/  0,0   api:80,web:80  no"),
        ),
        ("ingresses create bad -n web --host *.c.com --path /=web:80", Err("needs tls_secret or tls_passthrough")),
        ("clusters label eu region=eu", Ok("eu")),
        ("deployments delete api -n web", Ok("api deleted")),
        ("deployments get api -n web", Err("not_found")),
    ] {
        operator.check(command, want).await;
    }

    let env_file = operator.dir.path().join(".env");
    std::fs::write(&env_file, "# local\nexport USER='app'\nPASSWORD=\"p$1\"\n").unwrap();
    let template = concat!(env!("CARGO_MANIFEST_DIR"), "/../operator/examples/postgres.yaml");
    let kind = format!("kinds create postgres --field version=string --field replicas=int:1 --template {}", template);
    let secret = format!("secrets set db -n web PASSWORD=old --from-env-file {}", env_file.display());
    for (command, want) in [
        ("configs set app -n web mode=dev level=debug", Ok("app   2     2")),
        ("configs unset app -n web level", Ok("app   1     3")),
        ("configs unset app -n web level", Err("app has no key \"level\"")),
        ("configs set app -n web", Err("give KEY=VALUE")),
        ("configs history app -n web", Ok("  level,mode\n3")),
        ("configs rollback app -n web", Ok("app   2     4")),
        ("configs rollback app -n web --to 1", Ok("app   1     5")),
        ("configs get app -n web", Ok("\"mode\": \"prod\"")),
        (&secret, Ok("db    2     1")),
        ("secrets get db -n web", Ok("\"PASSWORD\": \"<hidden>\"")),
        ("-o json secrets list -n web", Ok("\"USER\": \"<hidden>\"")),
        ("-o json secrets set db -n web PASSWORD=p$2", Ok("\"PASSWORD\": \"<hidden>\"")),
        ("secrets rollback db -n web", Ok("db    2     3")),
        ("secrets get db -n web --show-values", Ok("\"PASSWORD\": \"old\"")),
        (&kind, Ok("version=string,replicas=int:1  yes")),
        ("create postgres mydb -n web", Err("field version is required")),
        ("create postgres mydb -n web --set version=17", Ok("replicas=1,version=17")),
        ("update postgres mydb -n web --set replicas=2", Ok("replicas=2,version=17")),
        ("update postgres mydb -n web --unset replicas", Ok("replicas=1,version=17")),
        ("list postgres", Ok("postgres  mydb")),
        ("get postgres mydb -n web", Ok("\"version\": \"17\"")),
        ("deployments list -n web", Ok("postgres:17")),
        ("services list -n web", Ok("5432/tcp")),
        ("kinds update postgres --remove-field replicas", Err("there is no field \"replicas\"")),
        ("kinds update postgres --field tls=bool:false", Ok("replicas=int:1,tls=bool:false  yes")),
        ("kinds update postgres --field tls=int:0", Ok("replicas=int:1,tls=int:0  yes")),
        ("kinds update postgres --remove-field tls", Ok("replicas=int:1  yes")),
        ("kinds delete postgres", Err("there are still 1 objects")),
        ("delete postgres mydb -n web", Ok("mydb deleted")),
        ("kinds delete postgres", Ok("postgres deleted")),
    ] {
        operator.check(command, want).await;
    }

    // An API key a third into its lifetime is replaced by the next command, and
    // the new one works.
    operator.run(&["users", "create", "ops"]).await.unwrap();
    let key = operator.run(&["api-keys", "create", "--user", "ops"]).await.unwrap();
    operator.login(key.trim(), "ops").await.unwrap();
    let mut config = operator.read_config();
    config["contexts"]["ops"]["renewed"] = json!("2020-01-02T03:04:05Z");
    std::fs::write(operator.config(), config.to_string()).unwrap();
    for _ in 0..2 {
        assert!(operator.run(&["whoami"]).await.unwrap().contains("ops"));
        assert_ne!(operator.read_config()["contexts"]["ops"]["token"], key.trim());
    }
    manager.kill().await.unwrap();
}
