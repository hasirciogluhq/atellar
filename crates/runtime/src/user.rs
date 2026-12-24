//! The user a container runs as, looked up in its root filesystem.

use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use containerd_client::types::Mount;
use nix::{
    fcntl::OFlag,
    mount::{MsFlags, mount},
    sched::{CloneFlags, unshare},
    unistd::{chdir, chroot},
};
use tokio::sync::oneshot;

/// Far above any real user database; an image must not fill the memory.
const MAX_FILE: u64 = 10 << 20;
/// Exists on every host; only covered in a mount namespace of its own.
const MOUNT_POINT: &str = "/run";

#[derive(Debug, Default, PartialEq)]
pub(crate) struct User {
    pub uid: u32,
    pub gid: u32,
    /// Includes the primary group.
    pub groups: Vec<u32>,
}

/// Looks up an image's USER (user, uid, user:group in names or numbers; empty is
/// root) in the root filesystem given by a snapshot's mounts.
pub(crate) async fn resolve(user: &str, rootfs: Vec<Mount>) -> Result<User> {
    let (tx, rx) = oneshot::channel();
    // The thread changes its root directory and mount namespace, so it cannot be
    // reused; both, and the mount, end with it.
    std::thread::spawn(move || tx.send(read_databases(&rootfs)));
    let (passwd, group) = rx.await?.context("read the image's users")?;
    lookup(user, passwd.as_deref(), group.as_deref())
}

fn read_databases(rootfs: &[Mount]) -> Result<(Option<String>, Option<String>)> {
    unshare(CloneFlags::CLONE_NEWNS)?;
    mount(None::<&str>, "/", None::<&str>, MsFlags::MS_SLAVE | MsFlags::MS_REC, None::<&str>)?;
    mount_read_only(rootfs)?;
    // Links in the image must resolve inside of it.
    chroot(MOUNT_POINT)?;
    chdir("/")?;
    Ok((read("/etc/passwd")?, read("/etc/group")?))
}

fn mount_read_only(rootfs: &[Mount]) -> Result<()> {
    let [rootfs] = rootfs else { bail!("{} root filesystem mounts", rootfs.len()) };
    let flags = MsFlags::MS_RDONLY | MsFlags::MS_NODEV | MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC;
    if rootfs.r#type != "overlay" {
        mount(
            Some(rootfs.source.as_str()),
            MOUNT_POINT,
            None::<&str>,
            MsFlags::MS_BIND | MsFlags::MS_REC,
            None::<&str>,
        )?;
        return Ok(());
    }
    let (upper, data) = lower_only(&rootfs.options)?;
    // Relative paths, since the kernel takes one page of options and the absolute
    // paths of an image with many layers do not fit.
    let snapshots = Path::new(&upper).ancestors().nth(2).context("overlay without snapshot directory")?;
    chdir(snapshots)?;
    let data = data.replace(&format!("{}/", snapshots.display()), "");
    Ok(mount(Some("overlay"), MOUNT_POINT, Some("overlay"), flags, Some(data.as_str()))?)
}

/// The options of an overlay with its writable layer made the topmost read-only
/// one, so that the snapshot is not in use when the container mounts it.
fn lower_only(options: &[String]) -> Result<(String, String)> {
    let upper = options.iter().find_map(|o| o.strip_prefix("upperdir=")).context("overlay without upperdir")?;
    let options = options.iter().filter(|o| !o.starts_with("upperdir=") && !o.starts_with("workdir="));
    let options = options.map(|o| match o.strip_prefix("lowerdir=") {
        Some(lower) => format!("lowerdir={upper}:{lower}"),
        None => o.clone(),
    });
    Ok((upper.to_owned(), options.collect::<Vec<_>>().join(",")))
}

fn read(path: &str) -> Result<Option<String>> {
    // The image may hold anything there; opening a fifo must not block.
    let open = OpenOptions::new().read(true).custom_flags(OFlag::O_NONBLOCK.bits()).open(path);
    let file: File = match open {
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return Ok(None),
        open => open.with_context(|| path.to_owned())?,
    };
    let metadata: fs::Metadata = file.metadata()?;
    ensure!(metadata.is_file() && metadata.len() <= MAX_FILE, "{path} is not a user database");
    let mut data = Vec::new();
    file.take(MAX_FILE).read_to_end(&mut data)?;
    Ok(Some(String::from_utf8_lossy(&data).into_owned()))
}

/// Parses one line of passwd(5) or group(5); broken numbers count as 0.
fn entry(line: &str) -> (&str, Vec<&str>) {
    let mut fields = line.trim().split(':');
    (fields.next().unwrap_or_default(), fields.collect())
}

fn number(fields: &[&str], index: usize) -> u32 {
    fields.get(index).and_then(|f| f.parse().ok()).unwrap_or(0)
}

fn lookup(user: &str, passwd: Option<&str>, group: Option<&str>) -> Result<User> {
    let users = || passwd.unwrap_or_default().lines().map(entry).filter(|(name, _)| !name.is_empty());
    let groups = || group.unwrap_or_default().lines().map(entry).filter(|(n, _)| !n.is_empty() && !n.starts_with('#'));
    // runc refuses ids above i32::MAX.
    let id = |s: &str| match s.parse::<i64>() {
        Ok(id) => i32::try_from(id).ok().filter(|id| *id >= 0).map(|id| Some(id as u32)).context("id out of range"),
        Err(_) => Ok(None),
    };
    let resolve = || -> Result<(u32, u32, Option<&str>)> {
        let (user, group) = match user.split_once(':') {
            Some((user, group)) => (user, Some(group)),
            None if user.is_empty() => ("0", Some("0")),
            None => (user, None),
        };
        let uid = id(user)?;
        let found = match uid {
            Some(uid) => users().find(|(_, f)| number(f, 1) == uid),
            None => Some(users().find(|(name, _)| *name == user).context("no such user")?),
        };
        let gid = match group {
            None => found.as_ref().map_or(0, |(_, f)| number(f, 2)),
            Some(group) => match id(group)? {
                Some(gid) => gid,
                None => number(&groups().find(|(name, _)| *name == group).context("no such group")?.1, 1),
            },
        };
        Ok((uid.unwrap_or_else(|| found.as_ref().map_or(0, |(_, f)| number(f, 1))), gid, found.map(|(name, _)| name)))
    };
    let (uid, gid, name) = resolve().with_context(|| format!("image user {user:?}"))?;
    // Root's groups count even without a user database entry.
    let name = if user.is_empty() { Some("root") } else { name };
    let mut supplementary: Vec<u32> = groups()
        .filter(|(group, f)| Some(*group) != name && f.get(2).is_some_and(|m| m.split(',').any(|m| Some(m) == name)))
        .map(|(_, f)| number(&f, 1))
        .collect();
    if !supplementary.contains(&gid) {
        supplementary.insert(0, gid);
    }
    Ok(User { uid, gid, groups: supplementary })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_up_users() {
        const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh\n\nweb:x:1000:1001::/:/bin/sh\nbroken:x:x\n";
        const GROUP: &str = "# comment\nroot:x:0:root\nwheel:x:10:root,web\nweb:x:1001:web\nmedia:x:44:web\n";
        for (user, want) in [
            ("", Some((0, 0, vec![0, 10]))),
            ("root", Some((0, 0, vec![0, 10]))),
            ("web", Some((1000, 1001, vec![1001, 10, 44]))),
            ("1000", Some((1000, 1001, vec![1001, 10, 44]))),
            ("web:media", Some((1000, 44, vec![10, 44]))),
            ("web:7", Some((1000, 7, vec![7, 10, 44]))),
            ("1000:media", Some((1000, 44, vec![10, 44]))),
            ("5000", Some((5000, 0, vec![0]))),
            ("5000:6000", Some((5000, 6000, vec![6000]))),
            ("broken", Some((0, 0, vec![0]))),
            ("nobody", None),
            ("web:nogroup", None),
            ("-1", None),
            ("2147483648", None),
            ("1:2:3", None),
        ] {
            let got = lookup(user, Some(PASSWD), Some(GROUP));
            let want = want.map(|(uid, gid, groups)| User { uid, gid, groups });
            assert_eq!(got.ok(), want, "{user:?}");
        }
    }

    #[test]
    fn looks_up_users_without_databases() {
        for (user, want) in [("", Some((0, 0))), ("7", Some((7, 0))), ("7:8", Some((7, 8))), ("root", None)] {
            let got = lookup(user, None, None).ok().map(|u| (u.uid, u.gid));
            assert_eq!(got, want, "{user:?}");
        }
    }

    #[test]
    fn overlay_options() {
        let options = ["index=off", "workdir=/s/9/work", "upperdir=/s/9/fs", "lowerdir=/s/2/fs:/s/1/fs"];
        let (upper, data) = lower_only(&options.map(String::from)).unwrap();
        assert_eq!((upper.as_str(), data.as_str()), ("/s/9/fs", "index=off,lowerdir=/s/9/fs:/s/2/fs:/s/1/fs"));
    }
}
