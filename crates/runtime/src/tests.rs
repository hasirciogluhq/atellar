//! Tests against the local containerd, which must hold busybox:1.37.

use std::{fs::File, os::unix::fs::MetadataExt, path::PathBuf, process::Command};

use containerd_client::services::v1::{CreateImageRequest, GetImageRequest};
use nix::{
    mount::{MntFlags, MsFlags, mount, umount2},
    sched::{CloneFlags, unshare},
};
use sha2::{Digest, Sha256};
use tempfile::{TempDir, tempdir};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::mpsc,
    task::JoinHandle,
};

use super::*;
use crate::log::tests::read_log;

const SOCKET: &str = "/run/containerd/containerd.sock";
const IMAGE: &str = "docker.io/library/busybox:1.37";
/// Generous: the test VMs may be emulated.
const PATIENCE: Duration = Duration::from_secs(120);

struct Node {
    client: Arc<Client>,
    dir: TempDir,
    exits: mpsc::UnboundedReceiver<Exit>,
    watcher: JoinHandle<()>,
}

impl Node {
    async fn new() -> Node {
        let client = Arc::new(Client::open(SOCKET).await.unwrap());
        assert!(client.pull(IMAGE).await.unwrap().starts_with("sha256:"));
        let (tx, exits) = mpsc::unbounded_channel();
        let watched = client.clone();
        let on_event = move |event| {
            if let Event::Exit(exit) = event {
                drop(tx.send(exit));
            }
        };
        let watcher = tokio::spawn(async move { watched.watch(on_event).await });
        Node { client, dir: tempdir().unwrap(), exits, watcher }
    }

    fn spec(&self, id: &str, script: &str) -> Spec {
        Spec {
            id: id.into(),
            image: IMAGE.into(),
            command: ["sh", "-c", script].map(String::from).to_vec(),
            log_path: self.dir.path().join(format!("{id}.log")),
            ..Default::default()
        }
    }

    async fn run(&self, spec: &Spec) -> Task {
        self.client.delete(&spec.id).await.unwrap();
        let task = self.client.create(spec).await.unwrap();
        assert_eq!(self.info(&spec.id).await.state, State::Created);
        self.client.start(&spec.id).await.unwrap();
        task
    }

    /// The next exit of a container, since its current start.
    async fn exit(&mut self, id: &str) -> Exit {
        let started = self.info(id).await.started_at.unwrap();
        let exits = &mut self.exits;
        let exit = async {
            loop {
                let exit = exits.recv().await.unwrap();
                if exit.id == id && exit.at >= started {
                    return exit;
                }
            }
        };
        timeout(PATIENCE, exit).await.expect("no exit")
    }

    async fn info(&self, id: &str) -> Info {
        self.client.list().await.unwrap().into_iter().find(|i| i.id == id).expect("not listed")
    }

    /// Ends the watcher, so that the client can be closed.
    async fn close(self) -> TempDir {
        self.watcher.abort();
        assert!(self.watcher.await.unwrap_err().is_cancelled());
        Arc::into_inner(self.client).expect("client still in use").close().await;
        self.dir
    }
}

fn text(path: &Path) -> String {
    read_log(path).into_iter().map(|(_, text)| text).collect()
}

async fn wait_log(path: &Path, want: &str) {
    let found = async {
        while !text(path).contains(want) {
            sleep(Duration::from_millis(50)).await;
        }
    };
    if timeout(PATIENCE, found).await.is_err() {
        panic!("the log lacks {want:?}: {}", text(path));
    }
}

#[tokio::test]
#[ignore = "needs root"]
async fn pulls_a_present_image() {
    let node = Node::new().await;
    let digest = node.client.pull(IMAGE).await.unwrap();
    assert_eq!(node.client.pull("busybox:1.37").await.unwrap(), digest);
    node.client.create(&Spec { image: "missing:1".into(), ..node.spec("missing-image", "") }).await.unwrap_err();
}

/// A registry with one image, served over plain HTTP as containerd allows for
/// localhost.
async fn registry(blobs: HashMap<String, (&'static str, Vec<u8>)>) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let serve = async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            // containerd tries TLS first and falls back when the answer is plain HTTP.
            if stream.fill_buf().await.unwrap().first() == Some(&0x16) {
                let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
                let _ = stream.shutdown().await;
                let _ = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
                continue;
            }
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") && stream.read_line(&mut request).await.unwrap() > 0 {}
            let path = request.split(' ').nth(1).unwrap_or_default().split('?').next().unwrap();
            let (status, kind, body) = match blobs.get(path.rsplit('/').next().unwrap()) {
                Some((kind, body)) => ("200 OK", *kind, body.as_slice()),
                None => ("404 Not Found", "text/plain", &b""[..]),
            };
            let digest = format!("sha256:{:x}", Sha256::digest(body));
            let length = body.len();
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {length}\r\nDocker-Content-Digest: {digest}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(head.as_bytes()).await;
            if !request.starts_with("HEAD") {
                let _ = stream.write_all(body).await;
            }
            let _ = stream.shutdown().await;
        }
    };
    (addr, tokio::spawn(serve))
}

#[tokio::test]
#[ignore = "needs root"]
async fn pulls_from_a_registry() {
    let node = Node::new().await;
    // One layer: busybox's shell and a user database.
    let root = node.dir.path().join("root");
    fs::create_dir(&root).unwrap();
    let copy = Spec {
        mounts: vec![Mount { source: root.clone(), target: "/image".into(), read_only: false }],
        ..node.spec("copies", "mkdir /image/bin; cp /bin/busybox /image/bin/sh; cp -a /lib* /image/; echo copied")
    };
    node.run(&copy).await;
    wait_log(&copy.log_path, "copied\n").await;
    node.client.delete(&copy.id).await.unwrap();
    fs::create_dir(root.join("etc")).unwrap();
    fs::write(root.join("etc/passwd"), "app:x:1234:77::/:/bin/sh\n").unwrap();
    fs::write(root.join("etc/group"), "app:x:77:\nmedia:x:44:app\n").unwrap();
    let tar = Command::new("tar").current_dir(&root).args(["-cf", "../root.tar", "."]).status().unwrap();
    assert!(tar.success());
    let layer = fs::read(root.with_extension("tar")).unwrap();

    let mut blobs = HashMap::new();
    let mut add = |kind: &'static str, blob: Vec<u8>| {
        let digest = format!("sha256:{:x}", Sha256::digest(&blob));
        let descriptor = json!({"mediaType": kind, "digest": digest, "size": blob.len()});
        blobs.insert(digest, (kind, blob));
        descriptor
    };
    let layer = add("application/vnd.oci.image.layer.v1.tar", layer);
    let config = json!({
        "os": "linux", "architecture": oci_spec::image::Arch::default().to_string(),
        "config": {"User": "app", "Entrypoint": ["/bin/sh", "-c"], "Env": ["PATH=/bin", "FROM=image"], "WorkingDir": "/etc"},
        "rootfs": {"type": "layers", "diff_ids": [layer["digest"]]},
    });
    let config = add("application/vnd.oci.image.config.v1+json", config.to_string().into());
    const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
    let manifest = json!({"schemaVersion": 2, "mediaType": MANIFEST, "config": config, "layers": [layer]});
    let manifest = add(MANIFEST, manifest.to_string().into());
    let digest = manifest["digest"].as_str().unwrap().to_owned();
    blobs.insert("1".into(), blobs[&digest].clone());

    let (addr, server) = registry(blobs).await;
    let image = format!("{addr}/app:1");
    assert_eq!(node.client.pull(&image).await.unwrap(), digest);
    node.client.pull(&format!("{addr}/app:2")).await.unwrap_err();
    server.abort();
    assert_eq!(node.client.pull(&image).await.unwrap(), digest, "a present image needs no registry");

    let mut spec = node.spec("image-config", "");
    spec.image = image;
    spec.command.clear();
    spec.args = vec![
        "while read l; do case $l in Uid*|Gid*|Groups*) echo $l;; esac; done </proc/self/status; echo $FROM $(pwd)"
            .into(),
    ];
    node.run(&spec).await;
    wait_log(&spec.log_path, "image /etc\n").await;
    let log = text(&spec.log_path);
    assert!(log.contains("Uid: 1234 1234 1234 1234\nGid: 77 77 77 77\nGroups: 44 77\n"), "{log}");
    node.client.delete(&spec.id).await.unwrap();
}

#[tokio::test]
#[ignore = "needs root"]
async fn runs_a_container() {
    let mut node = Node::new().await;
    let config = node.dir.path().join("config");
    fs::create_dir(&config).unwrap();
    fs::write(config.join("key"), "value").unwrap();
    let script = r#"echo "env=$FOO args=$0,$1 cwd=$(pwd) host=$(hostname) cfg=$(cat /config/key)"
echo oops >&2
touch /config/x 2>/dev/null || echo readonly
until [ -e /config/go ]; do sleep 0.1; done; exit 3"#;
    let spec = Spec {
        env: vec!["FOO=bar".into()],
        args: vec!["x".into(), "arg1".into()],
        working_dir: "/tmp".into(),
        mounts: vec![Mount { source: config.clone(), target: "/config".into(), read_only: true }],
        cpu_request_millis: 250,
        cpu_limit_millis: 500,
        memory_limit_bytes: 32 << 20,
        pids_limit: 50,
        labels: HashMap::from([("atellar.io/name".into(), "web".into())]),
        hostname: "web-1".into(),
        ..node.spec("runs", script)
    };
    let task = node.run(&spec).await;
    let cgroup = Path::new("/sys/fs/cgroup/atellar/runs");
    assert_eq!(task.cgroup_id, fs::metadata(cgroup).unwrap().ino());
    for (file, want) in [
        ("memory.max", "33554432"),
        ("memory.swap.max", "0"),
        ("memory.oom.group", "1"),
        ("pids.max", "50"),
        ("cpu.max", "50000 100000"),
    ] {
        assert_eq!(fs::read_to_string(cgroup.join(file)).unwrap().trim(), want, "{file}");
    }
    let info = node.info(&spec.id).await;
    assert_eq!(info.state, State::Running(task));
    assert_eq!(info.labels, spec.labels);
    assert_eq!(info.image_digest, node.client.pull(IMAGE).await.unwrap());
    assert!(info.started_at.unwrap().elapsed().unwrap() < PATIENCE);
    node.client.create(&spec).await.unwrap_err();
    assert_eq!(node.info(&spec.id).await.state, State::Running(task), "a duplicate must not touch it");

    wait_log(&spec.log_path, "readonly\n").await;
    fs::write(config.join("go"), "").unwrap();
    let exit = node.exit(&spec.id).await;
    assert_eq!(exit.code, 3);
    assert_eq!(node.info(&spec.id).await.state, State::Exited { code: 3, at: exit.at });
    let mut log = read_log(&spec.log_path);
    log.sort();
    let want = [
        ("stderr", "oops\n"),
        ("stdout", "env=bar args=x,arg1 cwd=/tmp host=web-1 cfg=value\n"),
        ("stdout", "readonly\n"),
    ];
    assert_eq!(log, want.map(|(stream, text)| (stream.to_owned(), text.to_owned())));
    node.client.delete(&spec.id).await.unwrap();
}

#[tokio::test]
#[ignore = "needs root"]
async fn restart_appends_to_the_log() {
    let mut node = Node::new().await;
    let spec = node.spec("restarts", "echo run");
    node.run(&spec).await;
    node.exit(&spec.id).await;
    node.client.restart(&spec.id).await.unwrap();
    node.client.start(&spec.id).await.unwrap();
    node.exit(&spec.id).await;
    node.client.restart(&spec.id).await.unwrap(); // flushes the second task's log
    assert_eq!(text(&spec.log_path), "run\nrun\n");
    node.client.restart(&spec.id).await.expect_err("its task has not exited");
    node.client.delete(&spec.id).await.unwrap();
}

/// A container that runs out of memory ends as a whole, so that it restarts.
#[tokio::test]
#[ignore = "needs root"]
async fn out_of_memory() {
    let mut node = Node::new().await;
    let spec = Spec { memory_limit_bytes: 16 << 20, ..node.spec("greedy", "tail /dev/zero; sleep 1000") };
    node.run(&spec).await;
    assert_eq!(node.exit(&spec.id).await.code, 137);
    node.client.delete(&spec.id).await.unwrap();
}

#[tokio::test]
#[ignore = "needs root"]
async fn removes_unused_images() {
    let node = Node::new().await;
    let spec = node.spec("user", "sleep 1000");
    node.run(&spec).await;
    let mut images = ImagesClient::new(node.client.channel.clone());
    let name = image::full_name(IMAGE).unwrap();
    let get = |name: &str| request(GetImageRequest { name: name.to_owned() });
    let mut image = images.get(get(&name)).await.unwrap().into_inner().image.unwrap();
    image.name = "example.com/unused:1".into();
    images.create(request(CreateImageRequest { image: Some(image), ..Default::default() })).await.unwrap();
    let hour = Duration::from_secs(3600);
    assert_eq!(node.client.remove_unused_images(SystemTime::now() - hour).await.unwrap(), 0);
    assert!(node.client.remove_unused_images(SystemTime::now()).await.unwrap() > 0);
    assert!(images.get(get("example.com/unused:1")).await.is_err());
    assert!(images.get(get(&name)).await.is_ok());
    node.client.delete(&spec.id).await.unwrap();
}

#[tokio::test]
#[ignore = "needs root"]
async fn stops_and_kills() {
    let node = Node::new().await;
    // pid 1 has no default signal handlers, so TERM is ignored.
    for (id, script, grace, code) in [
        ("handles-term", "trap 'echo term; exit 3' TERM; echo ready; while true; do sleep 0.1; done", 60, 3),
        ("ignores-term", "echo ready; exec sleep 1000", 1, 137),
    ] {
        let spec = node.spec(id, script);
        node.run(&spec).await;
        wait_log(&spec.log_path, "ready\n").await;
        let begin = Instant::now();
        let exit = node.client.stop(id, Duration::from_secs(grace)).await.unwrap().unwrap();
        assert_eq!(begin.elapsed() >= Duration::from_secs(grace), code == 137, "{id} took {:?}", begin.elapsed());
        assert_eq!((exit.id.as_str(), exit.code), (id, code));
        assert!(exit.at >= node.info(id).await.started_at.unwrap());
        assert_eq!(node.info(id).await.state, State::NoTask);
        assert_eq!(node.client.stop(id, Duration::ZERO).await.unwrap(), None);
        // The container stays and can run again.
        let task = node.client.restart(id).await.unwrap();
        node.client.start(id).await.unwrap();
        assert_eq!(node.info(id).await.state, State::Running(task));
        node.client.delete(id).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs root"]
async fn deletes_everything() {
    let node = Node::new().await;
    let spec = node.spec("deletes", "exec sleep 1000");
    node.run(&spec).await;
    for _ in 0..2 {
        node.client.delete(&spec.id).await.unwrap();
    }
    assert!(node.client.list().await.unwrap().iter().all(|i| i.id != spec.id));
    assert!(!fifo_dir(&spec.id).exists());
    // Nothing is left that a new one with the same ID could trip over, even when
    // creating fails halfway.
    let missing = Mount { source: "/no/such".into(), target: "/data".into(), read_only: true };
    node.client.create(&Spec { mounts: vec![missing], ..spec.clone() }).await.unwrap_err();
    assert!(node.client.list().await.unwrap().iter().all(|i| i.id != spec.id));
    // It runs even where no log can be written: here its path is a directory.
    node.run(&Spec { log_path: node.dir.path().into(), ..spec.clone() }).await;
    node.client.delete(&spec.id).await.unwrap();
}

#[tokio::test]
#[ignore = "needs root"]
async fn executes_commands() {
    let node = Node::new().await;
    let spec = node.spec("execs", "exec sleep 1000");
    let task = node.run(&spec).await;
    let exec = |script: &str, limit| {
        let command = ["sh", "-c", script].map(String::from);
        let client = node.client.clone();
        async move { client.exec("execs", &command, limit).await }
    };
    assert_eq!(exec("exit 0", PATIENCE).await.unwrap(), 0);
    assert_eq!(exec("echo out; exit 7", PATIENCE).await.unwrap(), 7);
    let begin = Instant::now();
    let error = exec("exec sleep 1000", Duration::from_secs(5)).await.unwrap_err();
    assert!(error.to_string().ends_with("timed out"), "{error}");
    assert!(begin.elapsed() < PATIENCE);

    // An abandoned one is killed too.
    let processes = || fs::read_to_string("/sys/fs/cgroup/atellar/execs/cgroup.procs").unwrap().lines().count();
    let running = tokio::spawn(exec("exec sleep 1000", PATIENCE * 10));
    let wait_for = async |count| {
        timeout(PATIENCE, async {
            while processes() != count {
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
    };
    wait_for(2).await;
    running.abort();
    wait_for(1).await;

    assert_eq!(node.info(&spec.id).await.state, State::Running(task));
    node.client.delete(&spec.id).await.unwrap();
    node.client.exec("execs", &["true".into()], PATIENCE).await.unwrap_err();
}

/// A network namespace bound to a file.
fn new_netns(path: &Path) {
    File::create(path).unwrap();
    let path = path.to_owned();
    std::thread::spawn(move || {
        unshare(CloneFlags::CLONE_NEWNET).unwrap();
        mount(Some("/proc/thread-self/ns/net"), &path, None::<&str>, MsFlags::MS_BIND, None::<&str>).unwrap();
    })
    .join()
    .unwrap();
}

#[tokio::test]
#[ignore = "needs root"]
async fn joins_the_network_namespace() {
    let node = Node::new().await;
    let joined = node.dir.path().join("netns");
    new_netns(&joined);
    for (id, netns, want) in [("joined", Some(&joined), &joined), ("host", None, &PathBuf::from("/proc/self/ns/net"))] {
        let spec = Spec { netns: netns.cloned(), ..node.spec(id, "readlink /proc/self/ns/net") };
        node.run(&spec).await;
        wait_log(&spec.log_path, &format!("net:[{}]\n", fs::metadata(want).unwrap().ino())).await;
        node.client.delete(id).await.unwrap();
    }
    umount2(&joined, MntFlags::MNT_DETACH).unwrap();
}

#[tokio::test]
#[ignore = "needs root"]
async fn privileged_and_default_rights() {
    let node = Node::new().await;
    let script =
        "mknod /tmp/kmsg c 1 11 && head -c 0 /tmp/kmsg && echo device; mount -t tmpfs x /tmp && echo mount; echo end";
    for (id, privileged, want) in [("privileged", true, "device\nmount\n"), ("unprivileged", false, "")] {
        let spec = Spec { privileged, ..node.spec(id, script) };
        node.run(&spec).await;
        wait_log(&spec.log_path, "end\n").await;
        let stdout: String = read_log(&spec.log_path).into_iter().filter(|e| e.0 == "stdout").map(|e| e.1).collect();
        assert_eq!(
            stdout,
            format!(
                "{want}end
"
            )
        );
        node.client.delete(id).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs root"]
async fn rotates_logs() {
    let mut node = Node::new().await;
    // 25000 lines of 1000 bytes: about 27 MB of JSON.
    let script = r"yes $(head -c 999 /dev/zero | tr '\000' x) | head -n 25000; echo done";
    let spec = node.spec("rotates", script);
    node.run(&spec).await;
    node.exit(&spec.id).await;
    wait_log(&spec.log_path, "done\n").await;
    let lines = ["", ".1", ".2"].map(|suffix| {
        let path = PathBuf::from(format!("{}{suffix}", spec.log_path.display()));
        assert!(fs::metadata(&path).unwrap().len() <= 10 << 20);
        read_log(&path).len()
    });
    assert_eq!(lines.iter().sum::<usize>(), 25_001);
    node.client.delete(&spec.id).await.unwrap();
}

/// Replaces the client while a container writes: no line is lost, and the container
/// keeps running.
#[tokio::test]
#[ignore = "needs root"]
async fn attaches_again() {
    let node = Node::new().await;
    let spec = node.spec("attaches", "i=0; while true; do echo $i; i=$((i+1)); usleep 1000; done");
    let task = node.run(&spec).await;
    wait_log(&spec.log_path, "\n20\n").await;
    let _dir = node.close().await;
    let before = text(&spec.log_path).lines().count();
    sleep(Duration::from_secs(2)).await;
    assert_eq!(text(&spec.log_path).lines().count(), before);

    let node = Node::new().await;
    assert_eq!(node.info(&spec.id).await.state, State::Running(task));
    wait_log(&spec.log_path, &format!("\n{}\n", before + 200)).await;
    node.client.stop(&spec.id, Duration::ZERO).await.unwrap();
    for (i, line) in text(&spec.log_path).lines().enumerate() {
        assert_eq!(line, i.to_string());
    }
    node.client.delete(&spec.id).await.unwrap();
}

/// A container outlives containerd, and its exit is reported even when nothing saw it.
#[tokio::test]
#[ignore = "needs root"]
async fn survives_containerd() {
    let mut node = Node::new().await;
    let start = "setsid containerd >/tmp/containerd.log 2>&1 </dev/null &";
    for (id, exits_while_down, code) in [("exits-later", false, 5), ("exits-unseen", true, UNKNOWN_EXIT_CODE)] {
        let go = node.dir.path().join(id);
        let script = format!("echo up; until [ -e /shared/{id} ]; do sleep 0.1; done; echo down; exit 5");
        let shared = Mount { source: node.dir.path().into(), target: "/shared".into(), read_only: false };
        let spec = Spec { mounts: vec![shared], ..node.spec(id, &script) };
        let task = node.run(&spec).await;
        wait_log(&spec.log_path, "up\n").await;
        assert!(Command::new("pkill").args(["-9", "-x", "containerd"]).status().unwrap().success());
        if exits_while_down {
            File::create(&go).unwrap();
            wait_log(&spec.log_path, "down\n").await;
        }
        assert!(Command::new("sh").args(["-c", start]).status().unwrap().success());
        while node.client.list().await.is_err() {
            sleep(Duration::from_millis(100)).await;
        }
        if !exits_while_down {
            assert_eq!(node.info(id).await.state, State::Running(task));
            File::create(&go).unwrap();
        }
        assert_eq!(node.exit(id).await.code, code);
        node.client.restart(id).await.unwrap();
        node.client.delete(id).await.unwrap();
    }
}
