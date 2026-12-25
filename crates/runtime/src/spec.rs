//! The OCI runtime spec of a container: containerd's default, the image's
//! configuration and what the container asks for.

use std::{
    collections::HashMap,
    fs,
    io::ErrorKind,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use atellar_api::v1::RuntimeClass;
use nix::{
    libc,
    sys::stat::{major, minor},
};
use oci_spec::image::Config;
use serde_json::{Value, json};

use crate::{NAMESPACE, user::User};

/// One container to run.
#[derive(Clone, Debug, Default)]
pub struct Spec {
    /// The containerd container ID, unique on the node.
    pub id: String,
    pub image: String,
    /// Replaces the image's entrypoint.
    pub command: Vec<String>,
    /// Replaces the image's command.
    pub args: Vec<String>,
    pub working_dir: String,
    /// `KEY=value` pairs that override the image's.
    pub env: Vec<String>,
    pub mounts: Vec<Mount>,
    /// The network namespace to join; `None` is the host's.
    pub netns: Option<PathBuf>,
    pub runtime: RuntimeClass,
    /// All capabilities and devices, no seccomp and a writable /sys.
    pub privileged: bool,
    /// Limits and requests; 0 is none.
    pub cpu_request_millis: i64,
    pub cpu_limit_millis: i64,
    pub memory_limit_bytes: i64,
    pub pids_limit: i64,
    /// Stored on the container and returned by [`Client::list`](crate::Client::list).
    pub labels: HashMap<String, String>,
    /// Receives stdout and stderr as JSON lines.
    pub log_path: PathBuf,
    pub hostname: String,
}

/// A bind mount.
#[derive(Clone, Debug)]
pub struct Mount {
    pub source: PathBuf,
    pub target: PathBuf,
    pub read_only: bool,
}

const CPU_PERIOD_MICROS: i64 = 100_000;

pub(crate) fn runtime_name(class: RuntimeClass) -> &'static str {
    match class {
        RuntimeClass::Gvisor => "io.containerd.runsc.v1",
        _ => "io.containerd.runc.v2",
    }
}

/// containerd's defaults without NET_RAW, which allows spoofing on the node's networks.
const CAPABILITIES: [&str; 13] = [
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_FSETID",
    "CAP_FOWNER",
    "CAP_MKNOD",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_SETFCAP",
    "CAP_SETPCAP",
    "CAP_NET_BIND_SERVICE",
    "CAP_SYS_CHROOT",
    "CAP_KILL",
    "CAP_AUDIT_WRITE",
];

pub(crate) fn oci_spec(spec: &Spec, image: &Config, user: &User) -> Result<Value> {
    let capabilities = if spec.privileged { own_capabilities()? } else { CAPABILITIES.to_vec() };
    let own_args =
        if spec.command.is_empty() { image.entrypoint().clone().unwrap_or_default() } else { spec.command.clone() };
    let args = match image.cmd() {
        Some(cmd) if spec.command.is_empty() && spec.args.is_empty() => cmd,
        _ => &spec.args,
    };
    let args = [own_args.as_slice(), args.as_slice()].concat();
    let working_dir = [spec.working_dir.as_str(), image.working_dir().as_deref().unwrap_or_default(), "/"];

    let mut namespaces =
        vec![json!({"type": "pid"}), json!({"type": "ipc"}), json!({"type": "uts"}), json!({"type": "mount"})];
    if let Some(netns) = &spec.netns {
        namespaces.push(json!({"type": "network", "path": netns}));
    }
    namespaces.push(json!({"type": "cgroup"}));

    let sysfs = if spec.privileged { "rw" } else { "ro" };
    let mut mounts = vec![
        json!({"destination": "/proc", "type": "proc", "source": "proc", "options": ["nosuid", "noexec", "nodev"]}),
        json!({"destination": "/dev", "type": "tmpfs", "source": "tmpfs", "options": ["nosuid", "strictatime", "mode=755", "size=65536k"]}),
        json!({"destination": "/dev/pts", "type": "devpts", "source": "devpts", "options": ["nosuid", "noexec", "newinstance", "ptmxmode=0666", "mode=0620", "gid=5"]}),
        json!({"destination": "/dev/shm", "type": "tmpfs", "source": "shm", "options": ["nosuid", "noexec", "nodev", "mode=1777", "size=65536k"]}),
        json!({"destination": "/dev/mqueue", "type": "mqueue", "source": "mqueue", "options": ["nosuid", "noexec", "nodev"]}),
        json!({"destination": "/sys", "type": "sysfs", "source": "sysfs", "options": ["nosuid", "noexec", "nodev", sysfs]}),
        json!({"destination": "/run", "type": "tmpfs", "source": "tmpfs", "options": ["nosuid", "strictatime", "mode=755", "size=65536k"]}),
    ];
    mounts.extend(spec.mounts.iter().map(|m| {
        let mode = if m.read_only { "ro" } else { "rw" };
        json!({"destination": m.target, "type": "bind", "source": m.source, "options": ["rbind", mode]})
    }));

    let mut resources = json!({"devices": [{"allow": spec.privileged, "access": "rwm"}]});
    if spec.cpu_request_millis > 0 {
        resources["cpu"]["shares"] = json!((spec.cpu_request_millis * 1024 / 1000).max(2));
    }
    if spec.cpu_limit_millis > 0 {
        // The kernel rejects quotas below 1 ms.
        resources["cpu"]["quota"] = json!((spec.cpu_limit_millis * CPU_PERIOD_MICROS / 1000).max(1000));
        resources["cpu"]["period"] = json!(CPU_PERIOD_MICROS);
    }
    if spec.memory_limit_bytes > 0 {
        // Swap equal to the limit means no swap: the limit is a hard memory cap.
        resources["memory"] = json!({"limit": spec.memory_limit_bytes, "swap": spec.memory_limit_bytes});
        if spec.runtime != RuntimeClass::Gvisor {
            // Out of memory the container ends and restarts, instead of going on
            // without the one process that the kernel picks.
            resources["unified"] = json!({"memory.oom.group": "1"});
        }
    }
    if spec.pids_limit > 0 {
        resources["pids"] = json!({"limit": spec.pids_limit});
    }

    let mut linux = json!({
        "cgroupsPath": format!("/{NAMESPACE}/{}", spec.id),
        "namespaces": namespaces,
        "resources": resources,
    });
    if spec.privileged {
        linux["devices"] = json!(host_devices(Path::new("/dev"))?);
    } else {
        linux["seccomp"] = seccomp();
        linux["maskedPaths"] = json!(masked_paths()?);
        linux["readonlyPaths"] = json!(["/proc/bus", "/proc/fs", "/proc/irq", "/proc/sys", "/proc/sysrq-trigger"]);
    }
    Ok(json!({
        "ociVersion": "1.1.0",
        "root": {"path": "rootfs"},
        "hostname": spec.hostname,
        "mounts": mounts,
        // No rlimits: containerd's default of 1024 open files is too low for
        // servers, so the shim's are inherited, like CRI does.
        "process": {
            "user": {"uid": user.uid, "gid": user.gid, "additionalGids": user.groups},
            "args": args,
            "env": merge_env(image.env().as_deref().unwrap_or_default(), &spec.env),
            "cwd": working_dir.into_iter().find(|d| !d.is_empty()),
            "capabilities": {"bounding": capabilities, "effective": capabilities, "permitted": capabilities},
            "noNewPrivileges": true,
        },
        "linux": linux,
    }))
}

/// Sets `KEY=value` overrides in place and appends new ones; a bare `KEY` unsets it.
fn merge_env(image: &[String], overrides: &[String]) -> Vec<String> {
    const DEFAULT: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
    let key = |entry: &str| entry.split('=').next().unwrap_or_default().to_owned();
    let mut env = if image.is_empty() { vec![DEFAULT.to_owned()] } else { image.to_vec() };
    for entry in overrides {
        let set = env.iter().position(|e| key(e) == key(entry));
        match (set, entry.contains('=')) {
            (Some(i), true) => env[i].clone_from(entry),
            (Some(i), false) => drop(env.remove(i)),
            (None, true) => env.push(entry.clone()),
            (None, false) => {}
        }
    }
    env
}

/// Kernel interfaces that leak host data; the last are per CPU.
fn masked_paths() -> Result<Vec<String>> {
    let mut paths = [
        "/proc/acpi",
        "/proc/asound",
        "/proc/interrupts",
        "/proc/kcore",
        "/proc/keys",
        "/proc/latency_stats",
        "/proc/timer_list",
        "/proc/timer_stats",
        "/proc/sched_debug",
        "/sys/firmware",
        "/sys/devices/virtual/powercap",
        "/proc/scsi",
    ]
    .map(String::from)
    .to_vec();
    for cpu in fs::read_dir("/sys/devices/system/cpu")? {
        let throttle = cpu?.path().join("thermal_throttle");
        if throttle.exists() {
            paths.push(throttle.display().to_string());
        }
    }
    Ok(paths)
}

/// Every device node below `dir`, as runc creates them in a container.
fn host_devices(dir: &Path) -> Result<Vec<Value>> {
    let mut devices = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| dir.display().to_string())? {
        let entry = entry?;
        let name = entry.file_name();
        let path = entry.path();
        let meta = match entry.metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => continue, // unplugged meanwhile
            meta => meta?,
        };
        let kind = match meta.file_type() {
            // The container has its own of these.
            t if t.is_dir()
                && ["pts", "shm", "fd", "mqueue", ".lxc", ".lxd-mounts", ".udev"].iter().any(|d| name == *d) =>
            {
                continue;
            }
            _ if name == "console" => continue,
            t if t.is_dir() => {
                devices.extend(host_devices(&path)?);
                continue;
            }
            t if t.is_block_device() => "b",
            t if t.is_char_device() => "c",
            _ => continue,
        };
        devices.push(json!({
            "type": kind, "path": path, "major": major(meta.rdev()), "minor": minor(meta.rdev()),
            "fileMode": meta.mode() & 0o7777, "uid": meta.uid(), "gid": meta.gid(),
        }));
    }
    Ok(devices)
}

/// The capabilities the agent itself has.
fn own_capabilities() -> Result<Vec<&'static str>> {
    /// In the order of their numbers.
    const ALL: [&str; 41] = [
        "CAP_CHOWN",
        "CAP_DAC_OVERRIDE",
        "CAP_DAC_READ_SEARCH",
        "CAP_FOWNER",
        "CAP_FSETID",
        "CAP_KILL",
        "CAP_SETGID",
        "CAP_SETUID",
        "CAP_SETPCAP",
        "CAP_LINUX_IMMUTABLE",
        "CAP_NET_BIND_SERVICE",
        "CAP_NET_BROADCAST",
        "CAP_NET_ADMIN",
        "CAP_NET_RAW",
        "CAP_IPC_LOCK",
        "CAP_IPC_OWNER",
        "CAP_SYS_MODULE",
        "CAP_SYS_RAWIO",
        "CAP_SYS_CHROOT",
        "CAP_SYS_PTRACE",
        "CAP_SYS_PACCT",
        "CAP_SYS_ADMIN",
        "CAP_SYS_BOOT",
        "CAP_SYS_NICE",
        "CAP_SYS_RESOURCE",
        "CAP_SYS_TIME",
        "CAP_SYS_TTY_CONFIG",
        "CAP_MKNOD",
        "CAP_LEASE",
        "CAP_AUDIT_WRITE",
        "CAP_AUDIT_CONTROL",
        "CAP_SETFCAP",
        "CAP_MAC_OVERRIDE",
        "CAP_MAC_ADMIN",
        "CAP_SYSLOG",
        "CAP_WAKE_ALARM",
        "CAP_BLOCK_SUSPEND",
        "CAP_AUDIT_READ",
        "CAP_PERFMON",
        "CAP_BPF",
        "CAP_CHECKPOINT_RESTORE",
    ];
    let status = fs::read_to_string("/proc/self/status")?;
    let effective = status.lines().find_map(|l| l.strip_prefix("CapEff:")).context("no CapEff in /proc/self/status")?;
    let effective = u64::from_str_radix(effective.trim(), 16)?;
    Ok(ALL.into_iter().enumerate().filter(|(bit, _)| effective & (1 << bit) != 0).map(|(_, name)| name).collect())
}

/// containerd's default seccomp profile for [`CAPABILITIES`]. Like containerd 2
/// it has no io_uring, a frequent way out of containers.
fn seccomp() -> Value {
    const ALLOWED: &str = "
    accept accept4 access adjtimex alarm bind brk cachestat capget capset chdir chmod chown chown32
    clock_adjtime clock_adjtime64 clock_getres clock_getres_time64 clock_gettime clock_gettime64 clock_nanosleep
    clock_nanosleep_time64 close close_range connect copy_file_range creat dup dup2 dup3 epoll_create
    epoll_create1 epoll_ctl epoll_ctl_old epoll_pwait epoll_pwait2 epoll_wait epoll_wait_old eventfd eventfd2
    execve execveat exit exit_group faccessat faccessat2 fadvise64 fadvise64_64 fallocate fanotify_mark fchdir
    fchmod fchmodat fchmodat2 fchown fchown32 fchownat fcntl fcntl64 fdatasync fgetxattr flistxattr flock fork
    fremovexattr fsetxattr fstat fstat64 fstatat64 fstatfs fstatfs64 fsync ftruncate ftruncate64 futex
    futex_requeue futex_time64 futex_wait futex_waitv futex_wake futimesat getcpu getcwd getdents getdents64
    getegid getegid32 geteuid geteuid32 getgid getgid32 getgroups getgroups32 getitimer getpeername getpgid
    getpgrp getpid getppid getpriority getrandom getresgid getresgid32 getresuid getresuid32 getrlimit
    get_robust_list getrusage getsid getsockname getsockopt get_thread_area gettid gettimeofday getuid getuid32
    getxattr inotify_add_watch inotify_init inotify_init1 inotify_rm_watch io_cancel ioctl io_destroy
    io_getevents io_pgetevents io_pgetevents_time64 ioprio_get ioprio_set io_setup io_submit ipc kill landlock_add_rule landlock_create_ruleset landlock_restrict_self
    lchown lchown32 lgetxattr link linkat listen listxattr llistxattr _llseek lremovexattr lseek lsetxattr lstat
    lstat64 madvise membarrier memfd_create memfd_secret mincore mkdir mkdirat mknod mknodat mlock mlock2
    mlockall map_shadow_stack mmap mmap2 mprotect mq_getsetattr mq_notify mq_open mq_timedreceive
    mq_timedreceive_time64 mq_timedsend mq_timedsend_time64 mq_unlink mremap msgctl msgget msgrcv msgsnd msync
    munlock munlockall munmap name_to_handle_at nanosleep newfstatat _newselect open openat openat2 pause
    pidfd_open pidfd_send_signal pipe pipe2 pkey_alloc pkey_free pkey_mprotect poll ppoll ppoll_time64 prctl
    pread64 preadv preadv2 prlimit64 process_mrelease pselect6 pselect6_time64 pwrite64 pwritev pwritev2 read
    readahead readlink readlinkat readv recv recvfrom recvmmsg recvmmsg_time64 recvmsg remap_file_pages
    removexattr rename renameat renameat2 restart_syscall rmdir rseq rt_sigaction rt_sigpending rt_sigprocmask
    rt_sigqueueinfo rt_sigreturn rt_sigsuspend rt_sigtimedwait rt_sigtimedwait_time64 rt_tgsigqueueinfo
    sched_getaffinity sched_getattr sched_getparam sched_get_priority_max sched_get_priority_min
    sched_getscheduler sched_rr_get_interval sched_rr_get_interval_time64 sched_setaffinity sched_setattr
    sched_setparam sched_setscheduler sched_yield seccomp select semctl semget semop semtimedop
    semtimedop_time64 send sendfile sendfile64 sendmmsg sendmsg sendto setfsgid setfsgid32 setfsuid setfsuid32
    setgid setgid32 setgroups setgroups32 setitimer setpgid setpriority setregid setregid32 setresgid
    setresgid32 setresuid setresuid32 setreuid setreuid32 setrlimit set_robust_list setsid setsockopt
    set_thread_area set_tid_address setuid setuid32 setxattr shmat shmctl shmdt shmget shutdown sigaltstack
    signalfd signalfd4 sigprocmask sigreturn socketcall socketpair splice stat stat64 statfs statfs64 statx
    symlink symlinkat sync sync_file_range syncfs sysinfo tee tgkill time timer_create timer_delete
    timer_getoverrun timer_gettime timer_gettime64 timer_settime timer_settime64 timerfd_create timerfd_gettime
    timerfd_gettime64 timerfd_settime timerfd_settime64 times tkill truncate truncate64 ugetrlimit umask uname
    unlink unlinkat utime utimensat utimensat_time64 utimes vfork vmsplice wait4 waitid waitpid write writev

    process_vm_readv process_vm_writev ptrace chroot";
    #[cfg(target_arch = "x86_64")]
    const ARCH: (&[&str], &str) = (&["SCMP_ARCH_X86_64", "SCMP_ARCH_X86", "SCMP_ARCH_X32"], "arch_prctl modify_ldt");
    #[cfg(target_arch = "aarch64")]
    const ARCH: (&[&str], &str) = (
        &["SCMP_ARCH_ARM", "SCMP_ARCH_AARCH64"],
        "arm_fadvise64_64 arm_sync_file_range sync_file_range2 breakpoint cacheflush set_tls",
    );
    const NAMESPACES: libc::c_int = libc::CLONE_NEWNS
        | libc::CLONE_NEWUTS
        | libc::CLONE_NEWIPC
        | libc::CLONE_NEWUSER
        | libc::CLONE_NEWPID
        | libc::CLONE_NEWNET
        | libc::CLONE_NEWCGROUP;

    let (architectures, arch_allowed) = ARCH;
    let names: Vec<&str> = ALLOWED.split_whitespace().chain(arch_allowed.split(' ')).collect();
    let when = |name: &str, op: &str, value: i64| json!({"names": [name], "action": "SCMP_ACT_ALLOW", "args": [{"index": 0, "value": value, "op": op}]});
    json!({
        "defaultAction": "SCMP_ACT_ERRNO",
        "architectures": architectures,
        "syscalls": [
            {"names": names, "action": "SCMP_ACT_ALLOW"},
            // Every family but AF_ALG and AF_VSOCK. One rule per range: libseccomp
            // joins several conditions on one argument with "or".
            when("socket", "SCMP_CMP_LT", libc::AF_ALG.into()),
            when("socket", "SCMP_CMP_EQ", i64::from(libc::AF_ALG) + 1),
            when("socket", "SCMP_CMP_GT", libc::AF_VSOCK.into()),
            when("personality", "SCMP_CMP_EQ", 0x0),
            when("personality", "SCMP_CMP_EQ", 0x0008),
            when("personality", "SCMP_CMP_EQ", 0x20000),
            when("personality", "SCMP_CMP_EQ", 0x20008),
            when("personality", "SCMP_CMP_EQ", 0xffff_ffff),
            // No new namespaces: (flags & NAMESPACES) == 0.
            when("clone", "SCMP_CMP_MASKED_EQ", NAMESPACES.into()),
            // clone3 hides its flags from seccomp; ENOSYS makes libc fall back to clone.
            {"names": ["clone3"], "action": "SCMP_ACT_ERRNO", "errnoRet": libc::ENOSYS},
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_names() {
        for (class, want) in [
            (RuntimeClass::Unspecified, "io.containerd.runc.v2"),
            (RuntimeClass::Runc, "io.containerd.runc.v2"),
            (RuntimeClass::Gvisor, "io.containerd.runsc.v1"),
        ] {
            assert_eq!(runtime_name(class), want);
        }
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn generate(spec: &Spec, image: Value) -> Value {
        let image: Config = serde_json::from_value(image).unwrap();
        oci_spec(spec, &image, &User { uid: 1, gid: 2, groups: vec![2, 3] }).unwrap()
    }

    fn namespace<'a>(spec: &'a Value, kind: &str) -> Option<&'a Value> {
        spec["linux"]["namespaces"].as_array().unwrap().iter().find(|n| n["type"] == kind)
    }

    #[test]
    fn defaults() {
        let spec = generate(&Spec { id: "c1".into(), ..Default::default() }, json!({}));
        assert!(namespace(&spec, "network").is_none());
        assert!(namespace(&spec, "cgroup").is_some());
        for set in ["bounding", "effective", "permitted"] {
            assert_eq!(spec["process"]["capabilities"][set], json!(CAPABILITIES));
        }
        assert_eq!(spec["process"]["noNewPrivileges"], true);
        assert_eq!(spec["process"]["user"], json!({"uid": 1, "gid": 2, "additionalGids": [2, 3]}));
        assert_eq!(spec["process"]["cwd"], "/");
        assert!(spec["process"].get("rlimits").is_none());
        let linux = &spec["linux"];
        assert_eq!(linux["cgroupsPath"], "/atellar/c1");
        assert_eq!(linux["seccomp"]["defaultAction"], "SCMP_ACT_ERRNO");
        assert!(!linux["seccomp"].to_string().contains("io_uring"));
        assert!(linux["maskedPaths"].as_array().unwrap().contains(&json!("/proc/kcore")));
        assert!(linux["readonlyPaths"].as_array().unwrap().contains(&json!("/proc/sys")));
        assert_eq!(linux["resources"], json!({"devices": [{"allow": false, "access": "rwm"}]}));
        assert!(linux.get("devices").is_none());
    }

    #[test]
    fn process() {
        let image = json!({"Entrypoint": ["/entry"], "Cmd": ["cmd"], "Env": ["PATH=/bin", "A=0", "B=0"], "WorkingDir": "/image"});
        for (command, args, want) in [
            (vec![], vec![], vec!["/entry", "cmd"]),
            (vec![], vec!["x"], vec!["/entry", "x"]),
            (vec!["/bin/sh", "-c"], vec!["echo hi"], vec!["/bin/sh", "-c", "echo hi"]),
            (vec!["/bin/sh"], vec![], vec!["/bin/sh"]),
        ] {
            let spec = Spec { command: strings(&command), args: strings(&args), ..Default::default() };
            assert_eq!(generate(&spec, image.clone())["process"]["args"], json!(want));
        }
        let own = Spec {
            working_dir: "/srv".into(),
            hostname: "web".into(),
            env: strings(&["A=1", "B", "C=2", "D"]),
            ..Default::default()
        };
        let spec = generate(&own, image.clone());
        assert_eq!((&spec["process"]["cwd"], &spec["hostname"]), (&json!("/srv"), &json!("web")));
        assert_eq!(spec["process"]["env"], json!(["PATH=/bin", "A=1", "C=2"]));
        assert_eq!(generate(&Spec::default(), image)["process"]["cwd"], "/image");
        let env = generate(&own, json!({}))["process"]["env"].clone();
        assert!(env[0].as_str().unwrap().starts_with("PATH=/usr/local/sbin:"), "{env}");
    }

    #[test]
    fn network_namespace() {
        let spec = generate(&Spec { netns: Some("/run/netns/c1".into()), ..Default::default() }, json!({}));
        assert_eq!(namespace(&spec, "network").unwrap()["path"], "/run/netns/c1");
    }

    #[test]
    fn mounts() {
        let mount =
            |source: &str, target: &str, read_only| Mount { source: source.into(), target: target.into(), read_only };
        let mounts = vec![mount("/a", "/etc/a", true), mount("/b", "/b", false)];
        let spec = generate(&Spec { mounts, ..Default::default() }, json!({}));
        assert_eq!(
            spec["mounts"].as_array().unwrap()[7..],
            [
                json!({"destination": "/etc/a", "type": "bind", "source": "/a", "options": ["rbind", "ro"]}),
                json!({"destination": "/b", "type": "bind", "source": "/b", "options": ["rbind", "rw"]}),
            ]
        );
    }

    #[test]
    fn limits() {
        let spec = Spec {
            cpu_request_millis: 500,
            cpu_limit_millis: 1500,
            memory_limit_bytes: 64 << 20,
            pids_limit: 100,
            ..Default::default()
        };
        let resources = generate(&spec, json!({}))["linux"]["resources"].clone();
        assert_eq!(resources["cpu"], json!({"shares": 512, "quota": 150_000, "period": 100_000}));
        assert_eq!(resources["memory"], json!({"limit": 64 << 20, "swap": 64 << 20}));
        assert_eq!(resources["unified"], json!({"memory.oom.group": "1"}));
        assert_eq!(resources["pids"], json!({"limit": 100}));

        let tiny = generate(&Spec { cpu_request_millis: 1, cpu_limit_millis: 1, ..Default::default() }, json!({}));
        assert_eq!(tiny["linux"]["resources"]["cpu"], json!({"shares": 2, "quota": 1000, "period": 100_000}));
    }

    #[test]
    fn privileged() {
        let spec = generate(&Spec { privileged: true, ..Default::default() }, json!({}));
        let linux = &spec["linux"];
        for restriction in ["seccomp", "maskedPaths", "readonlyPaths"] {
            assert!(linux.get(restriction).is_none(), "{restriction}");
        }
        assert_eq!(linux["resources"]["devices"], json!([{"allow": true, "access": "rwm"}]));
        let null = linux["devices"].as_array().unwrap().iter().find(|d| d["path"] == "/dev/null").unwrap();
        assert_eq!((&null["type"], &null["major"], &null["minor"]), (&json!("c"), &json!(1), &json!(3)));
        let sys = spec["mounts"].as_array().unwrap().iter().find(|m| m["destination"] == "/sys").unwrap();
        assert!(sys["options"].as_array().unwrap().contains(&json!("rw")));
    }
}
