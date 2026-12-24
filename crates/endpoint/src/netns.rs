//! Network namespaces. The namespace is a property of the thread, so code that
//! runs in another one gets a thread of its own that ends afterwards: runtime
//! threads never leave theirs.

use std::{
    fs, io,
    path::{Path, PathBuf},
    thread,
};

use anyhow::{Context, Result, anyhow};
use nix::{
    errno::Errno,
    mount::{MntFlags, MsFlags, mount, umount2},
    sched::{CloneFlags, setns, unshare},
    sys::statfs::{NSFS_MAGIC, statfs},
};
use tokio::{runtime::Handle, sync::oneshot};

const NETNS_DIR: &str = "/run/netns";

/// Runs `f` on a new thread, inside the current runtime.
async fn in_thread<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    let (tx, rx) = oneshot::channel();
    let runtime = Handle::current();
    thread::Builder::new().name("netns".into()).spawn(move || {
        let _guard = runtime.enter();
        // The caller may have been cancelled.
        let _ = tx.send(f());
    })?;
    rx.await.map_err(|_| anyhow!("netns thread panicked"))?
}

/// Runs `f` in the network namespace at `path`. Sockets it returns stay in
/// that namespace.
pub async fn in_netns<T: Send + 'static>(path: &Path, f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    let path = path.to_owned();
    in_thread(move || {
        let ns = fs::File::open(&path).with_context(|| path.display().to_string())?;
        setns(&ns, CloneFlags::CLONE_NEWNET).with_context(|| format!("enter {}", path.display()))?;
        f()
    })
    .await
}

/// Creates a persistent network namespace bound at /run/netns/`name` and
/// returns its path; an existing one is kept.
pub async fn new_netns(name: &str) -> Result<PathBuf> {
    let path = Path::new(NETNS_DIR).join(name);
    if statfs(&path).is_ok_and(|s| s.filesystem_type() == NSFS_MAGIC) {
        return Ok(path);
    }
    share_netns_dir().context(NETNS_DIR)?;
    fs::File::create(&path).with_context(|| path.display().to_string())?;
    let target = path.clone();
    let created = in_thread(move || {
        unshare(CloneFlags::CLONE_NEWNET)?;
        Ok(mount(Some("/proc/thread-self/ns/net"), &target, None::<&str>, MsFlags::MS_BIND, None::<&str>)?)
    })
    .await;
    if let Err(e) = created {
        // The error that matters is the first one.
        let _ = fs::remove_file(&path);
        return Err(e.context(format!("netns {name}")));
    }
    Ok(path)
}

/// Removes a namespace created by [`new_netns`]; removing a missing one is
/// fine. The namespace lives on while processes still use it.
pub fn delete_netns(name: &str) -> Result<()> {
    let path = Path::new(NETNS_DIR).join(name);
    match umount2(&path, MntFlags::MNT_DETACH) {
        Ok(()) | Err(Errno::EINVAL | Errno::ENOENT) => {}
        Err(e) => return Err(e).with_context(|| format!("netns {name}")),
    }
    match fs::remove_file(&path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e).with_context(|| path.display().to_string()),
        _ => Ok(()),
    }
}

/// Makes /run/netns a shared mount, like iproute2 does, so an unmount reaches
/// copies of it in other mount namespaces (containers) and does not keep
/// deleted namespaces alive.
fn share_netns_dir() -> Result<()> {
    fs::create_dir_all(NETNS_DIR)?;
    let none = None::<&str>;
    let share = || mount(none, NETNS_DIR, none, MsFlags::MS_SHARED | MsFlags::MS_REC, none);
    match share() {
        // Not a mount point yet.
        Err(Errno::EINVAL) => {
            mount(Some(NETNS_DIR), NETNS_DIR, none, MsFlags::MS_BIND | MsFlags::MS_REC, none)?;
            Ok(share()?)
        }
        result => Ok(result?),
    }
}
