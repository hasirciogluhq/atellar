//! Removes what deleted containers leave behind, before it fills the disk.

use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use atellar_api::v1;
use atellar_runtime::Client;
use nix::sys::statvfs::statvfs;
use tokio::time::interval;

use crate::container::Dirs;
use crate::desired::{runtime_id, spec_path};

const COLLECT_EVERY: Duration = Duration::from_secs(600);
/// The logs of a deleted container stay this long after its last line.
const KEEP_LOGS: Duration = Duration::from_secs(3600);
/// An image that just arrived may be meant for a container that comes next.
const KEEP_IMAGES: Duration = Duration::from_secs(3600);
/// Percent of the disk from which on nothing is kept that no container uses.
const FULL: u64 = 90;
const CONTAINERD: &str = "/var/lib/containerd";

pub async fn collect(dirs: &Dirs, runtime: &Client) -> ! {
    let mut tick = interval(COLLECT_EVERY);
    loop {
        tick.tick().await;
        let logs_full = used(&dirs.log).is_ok_and(|used| used >= FULL);
        let keep = if logs_full { Duration::ZERO } else { KEEP_LOGS };
        if let Err(e) = remove_logs(dirs, SystemTime::now() - keep) {
            tracing::warn!("logs of deleted containers: {e}");
        }
        if used(CONTAINERD.as_ref()).is_ok_and(|used| used >= FULL) {
            match runtime.remove_unused_images(SystemTime::now() - KEEP_IMAGES).await {
                Ok(0) => tracing::warn!("the disk of {CONTAINERD} is almost full"),
                Ok(removed) => {
                    tracing::warn!("the disk of {CONTAINERD} is almost full: removed {removed} unused images")
                }
                Err(e) => tracing::warn!("unused images: {e:#}"),
            }
        }
    }
}

/// The used percentage of the disk of `path`, as `df` counts it.
fn used(path: &Path) -> nix::Result<u64> {
    let stat = statvfs(path)?;
    let used = stat.blocks() - stat.blocks_free();
    Ok(100 * used / (used + stat.blocks_available()).max(1))
}

fn id(namespace: &str, name: &str) -> String {
    runtime_id(&v1::Meta { namespace: namespace.into(), name: name.into(), ..Default::default() })
}

/// Removes the logs of containers without a saved spec that were last written
/// before `until`.
fn remove_logs(dirs: &Dirs, until: SystemTime) -> io::Result<()> {
    let namespaces = match fs::read_dir(&dirs.log) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        namespaces => namespaces?,
    };
    for namespace in namespaces {
        let namespace = namespace?;
        for file in fs::read_dir(namespace.path())? {
            let file = file?;
            let (namespace, name) = (namespace.file_name(), file.file_name());
            let container = name.to_str().and_then(|name| name.rsplit_once(".log")).map(|(container, _)| container);
            let (Some(namespace), Some(container)) = (namespace.to_str(), container) else { continue };
            let exists = spec_path(&dirs.state, &id(namespace, container)).exists();
            if !exists && file.metadata()?.modified()? < until {
                fs::remove_file(file.path())?;
            }
        }
        // Fails unless it is empty.
        let _ = fs::remove_dir(namespace.path());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_of_deleted_containers_go() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = Dirs { log: dir.path().join("log"), run: dir.path().join("run"), state: dir.path().join("state") };
        let until = SystemTime::now() - KEEP_LOGS;
        remove_logs(&dirs, until).unwrap();
        fs::create_dir_all(dirs.state.join("containers")).unwrap();
        fs::write(spec_path(&dirs.state, &id("web", "api.v1")), "").unwrap();
        let old = until - Duration::from_secs(1);
        for (path, written) in [
            ("web/api.v1.log", old),
            ("web/api.v1.log.4", old),
            ("web/gone.log", old),
            ("web/gone.log.1", old),
            ("web/fresh.log", until + Duration::from_secs(1)),
            ("shop/gone.log", old),
        ] {
            let path = dirs.log.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::File::create(path).unwrap().set_modified(written).unwrap();
        }
        let left = || {
            let mut left = Vec::new();
            for namespace in fs::read_dir(&dirs.log).unwrap().map(Result::unwrap) {
                let files = fs::read_dir(namespace.path()).unwrap().map(|f| f.unwrap().file_name());
                left.extend(files.map(|f| f.into_string().unwrap()));
            }
            left.sort();
            left
        };
        remove_logs(&dirs, until).unwrap();
        assert_eq!(left(), ["api.v1.log", "api.v1.log.4", "fresh.log"]);
        assert!(!dirs.log.join("shop").exists());
        remove_logs(&dirs, SystemTime::now()).unwrap();
        assert_eq!(left(), ["api.v1.log", "api.v1.log.4"]);
    }
}
