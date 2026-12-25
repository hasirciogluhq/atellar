//! Startup, liveness and readiness probes of a container.

use std::future::pending;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use atellar_api::v1;
use atellar_origin::Route;
use bytes::Bytes;
use http::{Request, header};
use http_body_util::Empty;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_util::task::AbortOnDropHandle;
use v1::__buffa::oneof::probe::Handler;

use crate::container::Runtime;

/// How the probes of one container reach it.
pub struct Prober {
    pub runtime: Arc<dyn Runtime>,
    pub id: String,
    pub addr: IpAddr,
    pub route: Route,
}

impl Prober {
    /// Runs one attempt.
    async fn check(&self, probe: &v1::Probe) -> Result<()> {
        let limit = seconds(probe.timeout_seconds, 1);
        let attempt = async {
            match &probe.handler {
                Some(Handler::Exec(exec)) => {
                    let code = self.runtime.exec(&self.id, &exec.command, limit).await?;
                    ensure!(code == 0, "exit code {code}");
                }
                Some(Handler::Tcp(tcp)) => drop(self.route.connect(self.address(tcp.port)?).await?),
                Some(Handler::Http(http)) => self.get(self.address(http.port)?, &http.path).await?,
                None => bail!("probe without a handler"),
            }
            Ok(())
        };
        timeout(limit, attempt).await?
    }

    fn address(&self, port: i32) -> Result<SocketAddr> {
        Ok(SocketAddr::new(self.addr, port.try_into().context("port")?))
    }

    /// Sends a GET; a redirect counts as success and is not followed.
    async fn get(&self, addr: SocketAddr, path: &str) -> Result<()> {
        let path = if path.is_empty() { "/" } else { path };
        let request = Request::get(path).header(header::HOST, addr.to_string()).body(Empty::<Bytes>::new())?;
        let tcp = TokioIo::new(self.route.connect(addr).await?);
        let (mut http, connection) = http1::handshake(tcp).await?;
        let _connection = AbortOnDropHandle::new(tokio::spawn(connection));
        let status = http.send_request(request).await?.status();
        ensure!(status.is_success() || status.is_redirection(), "HTTP status {status}");
        Ok(())
    }

    /// The next attempt of a probe that never succeeded: a period later, but a
    /// success counts as soon as extra attempts see it, so a container that
    /// starts in a moment does not wait for the period.
    async fn soon(&self, probe: &v1::Probe) -> bool {
        let next = Instant::now() + period(probe);
        let mut pause = Duration::from_millis(100);
        while Instant::now() + pause < next {
            sleep(pause).await;
            if self.check(probe).await.is_ok() {
                return true;
            }
            pause *= 2;
        }
        sleep_until(next).await;
        self.check(probe).await.is_ok()
    }

    /// Probes a container whose task started at `started`: the startup probe
    /// until it succeeds, then liveness and readiness, each on its own period.
    /// It returns why the task must stop, and only then. `ready` gets every
    /// result of the readiness probe.
    pub async fn watch(&self, spec: &v1::ContainerSpec, started: SystemTime, ready: impl Fn(bool)) -> &'static str {
        if let Some(probe) = spec.startup_probe.as_option() {
            let mut tracker = Tracker::new(probe);
            delay(probe, started).await;
            let mut ok = self.check(probe).await.is_ok();
            while tracker.observe(ok) != Outcome::Ok {
                if tracker.outcome == Outcome::Failed {
                    return "startup probe failed";
                }
                ok = self.soon(probe).await;
            }
        }
        let live = async {
            let Some(probe) = spec.liveness_probe.as_option() else { return pending().await };
            let mut tracker = Tracker::new(probe);
            delay(probe, started).await;
            while tracker.observe(self.check(probe).await.is_ok()) != Outcome::Failed {
                sleep(period(probe)).await;
            }
        };
        let readiness = async {
            let Some(probe) = spec.readiness_probe.as_option() else { return pending::<()>().await };
            let mut tracker = Tracker::new(probe);
            delay(probe, started).await;
            let mut ok = self.check(probe).await.is_ok();
            loop {
                ready(tracker.observe(ok) == Outcome::Ok);
                if tracker.outcome == Outcome::Pending {
                    ok = self.soon(probe).await;
                } else {
                    sleep(period(probe)).await;
                    ok = self.check(probe).await.is_ok();
                }
            }
        };
        tokio::select! {
            () = live => "liveness probe failed",
            () = readiness => unreachable!("the readiness probe never ends"),
        }
    }
}

/// Waits for the rest of a probe's initial delay.
async fn delay(probe: &v1::Probe, started: SystemTime) {
    let delay = Duration::from_secs(probe.initial_delay_seconds.max(0) as u64);
    sleep(delay.saturating_sub(started.elapsed().unwrap_or_default())).await;
}

fn period(probe: &v1::Probe) -> Duration {
    seconds(probe.period_seconds, 10)
}

fn seconds(set: i32, default: u64) -> Duration {
    Duration::from_secs(u64::try_from(set).ok().filter(|s| *s > 0).unwrap_or(default))
}

/// What the attempts of a probe say so far.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    Pending,
    Ok,
    /// As many failures in a row as its threshold.
    Failed,
}

/// Counts consecutive results: one success is enough, failures must repeat.
struct Tracker {
    threshold: i32,
    failures: i32,
    outcome: Outcome,
}

impl Tracker {
    fn new(probe: &v1::Probe) -> Self {
        let threshold = if probe.failure_threshold > 0 { probe.failure_threshold } else { 3 };
        Self { threshold, failures: 0, outcome: Outcome::Pending }
    }

    fn observe(&mut self, ok: bool) -> Outcome {
        if ok {
            (self.failures, self.outcome) = (0, Outcome::Ok);
        } else {
            self.failures += 1;
            if self.failures >= self.threshold {
                self.outcome = Outcome::Failed;
            }
        }
        self.outcome
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::sync::Mutex;

    use axum::Router;
    use axum::http::StatusCode;
    use axum::response::Redirect;
    use axum::routing::get;
    use tokio::net::TcpListener;

    use super::*;
    use crate::tests::FakeRuntime;

    fn exec(command: &[&str]) -> Handler {
        let command = command.iter().map(|c| c.to_string()).collect();
        v1::ExecAction { command, ..Default::default() }.into()
    }

    fn probe(handler: Handler) -> v1::Probe {
        v1::Probe { handler: Some(handler), ..Default::default() }
    }

    fn prober(runtime: Arc<FakeRuntime>) -> Prober {
        Prober { runtime, id: "web_api".into(), addr: Ipv4Addr::LOCALHOST.into(), route: Route::Host }
    }

    #[tokio::test]
    async fn checks() {
        let app = Router::new()
            .route("/", get(|| async {}))
            .route("/moved", get(|| async { Redirect::to("/elsewhere") }))
            .route("/down", get(|| async { StatusCode::SERVICE_UNAVAILABLE }))
            .route("/slow", get(|| async { sleep(Duration::from_secs(5)).await }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = i32::from(listener.local_addr().unwrap().port());
        let _server = AbortOnDropHandle::new(tokio::spawn(async move { axum::serve(listener, app).await }));
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port().into();

        // Its exit code is the number of arguments.
        let runtime = Arc::new(FakeRuntime::default());
        *runtime.exec.lock().unwrap() = Box::new(|command| match command {
            [one] if one == "broken" => bail!("no such task"),
            _ => Ok(command.len() as i32 - 1),
        });
        let prober = prober(runtime);
        let http = |path: &str| v1::HTTPGetAction { path: path.into(), port, ..Default::default() }.into();
        let tcp = |port| v1::TCPSocketAction { port, ..Default::default() }.into();
        for (name, probe, ok) in [
            ("exec success", probe(exec(&["true"])), true),
            ("exec non-zero", probe(exec(&["false", "x"])), false),
            ("exec error", probe(exec(&["broken"])), false),
            ("tcp open", probe(tcp(port)), true),
            ("tcp closed", probe(tcp(closed)), false),
            ("bad port", probe(tcp(70000)), false),
            ("http 200", probe(http("/")), true),
            ("http without a path", probe(http("")), true),
            ("http query", probe(http("/?a=b")), true),
            ("http redirect", probe(http("/moved")), true),
            ("http 503", probe(http("/down")), false),
            ("http 404", probe(http("/none")), false),
            ("http timeout", probe(http("/slow")), false),
            ("no handler", v1::Probe::default(), false),
        ] {
            let result = prober.check(&probe).await;
            assert_eq!(result.is_ok(), ok, "{name}: {result:?}");
        }
    }

    #[test]
    fn failures_must_repeat() {
        use Outcome::{Failed, Ok, Pending};
        let mut tracker = Tracker::new(&v1::Probe { failure_threshold: 2, ..Default::default() });
        for (i, (ok, want)) in
            [(false, Pending), (true, Ok), (false, Ok), (false, Failed), (true, Ok)].into_iter().enumerate()
        {
            assert_eq!(tracker.observe(ok), want, "step {i}");
        }
        let mut tracker = Tracker::new(&v1::Probe::default());
        assert_eq!([false; 3].map(|ok| tracker.observe(ok)), [Pending, Pending, Failed]);
    }

    /// Runs the probes of `spec` for `run`; the named commands fail from the
    /// given second on. Returns why and when it must stop, and the readiness
    /// changes with their times.
    async fn run(
        spec: v1::ContainerSpec,
        fails: &'static [(&str, std::ops::Range<u64>)],
        run: u64,
    ) -> (Option<(&'static str, u64)>, Vec<(u64, bool)>) {
        let start = Instant::now();
        let runtime = Arc::new(FakeRuntime::default());
        *runtime.exec.lock().unwrap() = Box::new(move |command| {
            let now = start.elapsed().as_secs();
            Ok(fails.iter().any(|(name, when)| *name == command[0] && when.contains(&now)).into())
        });
        let changes = Mutex::new(Vec::<(u64, bool)>::new());
        let ready = |ready| {
            let mut changes = changes.lock().unwrap();
            if changes.last().is_none_or(|(_, last)| *last != ready) {
                changes.push((start.elapsed().as_secs(), ready));
            }
        };
        let stopped = timeout(Duration::from_secs(run), prober(runtime).watch(&spec, SystemTime::now(), ready)).await;
        (stopped.ok().map(|why| (why, start.elapsed().as_secs())), changes.into_inner().unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn watches() {
        let every = |seconds, name| v1::Probe { period_seconds: seconds, ..probe(exec(&[name])) };
        let all = || v1::ContainerSpec {
            startup_probe: every(2, "startup").into(),
            liveness_probe: every(3, "live").into(),
            readiness_probe: every(5, "ready").into(),
            ..Default::default()
        };
        assert_eq!(run(v1::ContainerSpec::default(), &[], 1000).await, (None, vec![]), "no probes");
        assert_eq!(run(all(), &[], 100).await, (None, vec![(0, true)]), "healthy");
        assert_eq!(
            run(all(), &[("startup", 0..100)], 100).await,
            (Some(("startup probe failed", 4)), vec![]),
            "startup fails, nothing else runs"
        );
        assert_eq!(run(all(), &[("startup", 0..3)], 100).await, (None, vec![(3, true)]), "slow start");
        assert_eq!(
            run(all(), &[("live", 20..100)], 100).await,
            (Some(("liveness probe failed", 27)), vec![(0, true)]),
            "liveness fails three times"
        );
        assert_eq!(
            run(all(), &[("ready", 0..8), ("ready", 20..37)], 100).await,
            (None, vec![(0, false), (8, true), (33, false), (38, true)]),
            "readiness follows"
        );
        let delayed = v1::ContainerSpec {
            readiness_probe: v1::Probe { initial_delay_seconds: 30, ..every(5, "ready") }.into(),
            ..Default::default()
        };
        assert_eq!(run(delayed, &[], 100).await, (None, vec![(30, true)]), "initial delay");
    }
}
