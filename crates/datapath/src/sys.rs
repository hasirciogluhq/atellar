//! The bpf syscalls aya has no API for.

use std::{
    ffi::CString,
    io,
    os::{
        fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
        unix::ffi::OsStrExt as _,
    },
    path::Path,
};

use aya_obj::generated::{bpf_attr, bpf_cmd, bpf_link_info};
use nix::libc;

fn bpf(cmd: bpf_cmd, attr: &bpf_attr) -> io::Result<i32> {
    // SAFETY: the callers set the fields `cmd` reads; the rest is zero.
    match unsafe { libc::syscall(libc::SYS_bpf, cmd as libc::c_long, attr, size_of::<bpf_attr>()) } {
        -1 => Err(io::Error::last_os_error()),
        ret => Ok(ret as i32),
    }
}

/// Opens an object pinned in bpffs; aya cannot open one read-only.
pub fn open_pinned(path: &Path, flags: u32) -> io::Result<OwnedFd> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: bpf_attr is plain data; `path` outlives the call, which returns a new descriptor.
    unsafe {
        let mut attr: bpf_attr = std::mem::zeroed();
        attr.__bindgen_anon_4.pathname = path.as_ptr() as u64;
        attr.__bindgen_anon_4.file_flags = flags;
        bpf(bpf_cmd::BPF_OBJ_GET, &attr).map(|fd| OwnedFd::from_raw_fd(fd))
    }
}

/// Describes a link; aya's `LinkInfo` hides the target.
pub fn link_info(link: &OwnedFd) -> io::Result<bpf_link_info> {
    // SAFETY: both structs are plain data; `info` outlives the call and has the given size.
    unsafe {
        let mut info: bpf_link_info = std::mem::zeroed();
        let mut attr: bpf_attr = std::mem::zeroed();
        attr.info.bpf_fd = link.as_raw_fd() as u32;
        attr.info.info_len = size_of_val(&info) as u32;
        attr.info.info = &raw mut info as u64;
        bpf(bpf_cmd::BPF_OBJ_GET_INFO_BY_FD, &attr)?;
        Ok(info)
    }
}

/// Detaches a link at once; closing or unpinning the last reference to it does so a moment later.
pub fn detach_link(link: &OwnedFd) -> io::Result<()> {
    // SAFETY: bpf_attr is plain data.
    let mut attr: bpf_attr = unsafe { std::mem::zeroed() };
    attr.link_detach.link_fd = link.as_raw_fd() as u32;
    bpf(bpf_cmd::BPF_LINK_DETACH, &attr).map(drop)
}
