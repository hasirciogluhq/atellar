//! What the node reports about itself.

use std::env;
use std::fs;
use std::net::IpAddr;
use std::time::{Duration, SystemTime};

use atellar_api::{resource, timestamp, v1};
use atellar_stream::Feed;
use ipnet::IpNet;
use nix::ifaddrs::getifaddrs;
use nix::net::if_::InterfaceFlags;
use nix::sys::utsname::uname;
use tokio::time::interval;

const HEARTBEAT_EVERY: Duration = Duration::from_secs(10);

/// The containerd shim that provides the gVisor runtime class.
const GVISOR_SHIM: &str = "containerd-shim-runsc-v1";

/// Name prefixes of host-local virtual interfaces (Docker, libvirt, veth
/// peers); their addresses repeat on every host and are never an underlay.
const LOCAL_INTERFACES: &[&str] = &["atl", "docker", "br-", "veth", "virbr"];

/// Re-sends the node's status, with its addresses read again each time.
pub async fn heartbeat(state: &Feed, node: &str, wireguard_public_key: String) -> ! {
    let facts = v1::NodeStatus { wireguard_public_key, ..facts() };
    let mut tick = interval(HEARTBEAT_EVERY);
    loop {
        tick.tick().await;
        let status = v1::NodeStatus {
            addresses: addresses().iter().map(IpNet::to_string).collect(),
            last_heartbeat: timestamp(SystemTime::now()).into(),
            ..facts.clone()
        };
        let meta = v1::Meta { name: node.to_owned(), ..Default::default() };
        let node = v1::Node { meta: meta.into(), status: status.into(), ..Default::default() };
        state.put(&atellar_stream::object_key("nodes", &node.meta), resource(node.clone()));
    }
}

/// Describes the machine.
fn facts() -> v1::NodeStatus {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let memory = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let capacity =
        v1::NodeResources { cpu_millis: cpus as i64 * 1000, memory_bytes: total_memory(&memory), ..Default::default() };
    let mut runtime_classes = vec![v1::RuntimeClass::Runc.into()];
    let path = env::var_os("PATH").unwrap_or_default();
    if env::split_paths(&path).any(|dir| dir.join(GVISOR_SHIM).is_file()) {
        runtime_classes.push(v1::RuntimeClass::Gvisor.into());
    }
    v1::NodeStatus {
        os: os_name(&fs::read_to_string("/etc/os-release").unwrap_or_default()),
        // The names container images use.
        arch: match env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            other => other,
        }
        .into(),
        kernel: uname().map(|u| u.release().to_string_lossy().into_owned()).unwrap_or_default(),
        agent_version: concat!("v", env!("CARGO_PKG_VERSION")).into(),
        capacity: capacity.into(),
        runtime_classes,
        ..Default::default()
    }
}

/// PRETTY_NAME of an os-release file.
fn os_name(os_release: &str) -> String {
    let name = os_release.lines().find_map(|line| line.trim().strip_prefix("PRETTY_NAME="));
    name.map_or("linux", |name| name.trim_matches('"')).into()
}

/// MemTotal of /proc/meminfo in bytes.
fn total_memory(meminfo: &str) -> i64 {
    let total = meminfo.lines().find_map(|line| line.strip_prefix("MemTotal:"));
    let kib = total.and_then(|total| total.split_whitespace().next()?.parse::<i64>().ok());
    kib.unwrap_or(0) << 10
}

/// The node's own interface addresses with prefix, the candidates for underlay
/// segments.
pub fn addresses() -> Vec<IpNet> {
    let Ok(all) = getifaddrs() else { return Vec::new() };
    all.filter(|i| {
        i.flags.contains(InterfaceFlags::IFF_UP)
            && !i.flags.contains(InterfaceFlags::IFF_LOOPBACK)
            && !LOCAL_INTERFACES.iter().any(|prefix| i.interface_name.starts_with(prefix))
    })
    .filter_map(|i| {
        let ip = |a: nix::sys::socket::SockaddrStorage| {
            a.as_sockaddr_in().map(|a| IpAddr::V4(a.ip())).or(a.as_sockaddr_in6().map(|a| IpAddr::V6(a.ip())))
        };
        let (addr, mask) = (ip(i.address?)?, ip(i.netmask?)?);
        global(addr).then(|| IpNet::with_netmask(addr, mask).ok())?
    })
    .collect()
}

fn global(addr: IpAddr) -> bool {
    let link_local = match addr {
        IpAddr::V4(a) => a.is_link_local() || a.is_broadcast(),
        IpAddr::V6(a) => a.is_unicast_link_local(),
    };
    !(link_local || addr.is_loopback() || addr.is_multicast() || addr.is_unspecified())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_system_files() {
        let alpine = "NAME=\"Alpine Linux\"\nID=alpine\nPRETTY_NAME=\"Alpine Linux v3.22\"\n";
        assert_eq!(os_name(alpine), "Alpine Linux v3.22");
        assert_eq!(os_name("PRETTY_NAME=Debian\n"), "Debian");
        assert_eq!(os_name("ID=x\n"), "linux");
        assert_eq!(total_memory("MemTotal:        2000 kB\nMemFree:         1 kB\n"), 2_048_000);
        assert_eq!(total_memory(""), 0);
    }

    #[test]
    fn global_addresses() {
        for (addr, want) in [
            ("10.0.1.5", true),
            ("203.0.113.1", true),
            ("fd00::5", true),
            ("2001:db8::1", true),
            ("127.0.0.1", false),
            ("169.254.1.1", false),
            ("255.255.255.255", false),
            ("224.0.0.1", false),
            ("fe80::1", false),
            ("ff02::1", false),
            ("::", false),
        ] {
            assert_eq!(global(addr.parse().unwrap()), want, "{addr}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reports_the_node() {
        let state = Feed::default();
        let beat = heartbeat(&state, "n1", "key".into());
        assert!(tokio::time::timeout(Duration::from_secs(1), beat).await.is_err());
        let sent = state.get("nodes//n1").expect("node status");
        let Some(atellar_api::ResourceKind::Node(node)) = &sent.kind else { panic!("{sent:?}") };
        let status = &node.status;
        assert_eq!((node.meta.name.as_str(), status.wireguard_public_key.as_str()), ("n1", "key"));
        assert!(status.capacity.cpu_millis >= 1000 && status.capacity.memory_bytes > 0, "{status:?}");
        assert!(status.last_heartbeat.is_set() && !status.kernel.is_empty());
    }
}
