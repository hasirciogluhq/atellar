//! Attachment of the programs. They stay attached when the agent exits: TCX and
//! cgroup links are pinned under the links directory, clsact filters live with
//! their device. Attaching again swaps the program atomically.

use std::{
    fs, io, mem,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
};

use anyhow::Context as _;
use aya::programs::{
    CgroupAttachMode, CgroupSockAddr, LinkOrder, ProgramError, SchedClassifier, TcAttach, TcAttachType,
    links::{FdLink, Link as _, LinkError, PinnedLink},
    tc::{self, NlOptions, SchedClassifierLink, TcError, TcHandle},
};
use aya_obj::generated::bpf_link_type;
use nix::{ifaddrs::getifaddrs, libc, net::if_::if_indextoname};

use crate::{Datapath, sys};

/// The programs of the socket load balancer and the names of their links.
const CGROUP_HOOKS: [(&str, &str); 8] = [
    ("connect4", "CGroupInet4Connect"),
    ("connect6", "CGroupInet6Connect"),
    ("sendmsg4", "CGroupUDP4Sendmsg"),
    ("sendmsg6", "CGroupUDP6Sendmsg"),
    ("recvmsg4", "CGroupUDP4Recvmsg"),
    ("recvmsg6", "CGroupUDP6Recvmsg"),
    ("getpeername4", "CgroupInet4GetPeername"),
    ("getpeername6", "CgroupInet6GetPeername"),
];

/// The one clsact filter Atellar owns per device and direction.
const FILTER_PRIORITY: u16 = 1;
const FILTER_HANDLE: TcHandle = TcHandle::new(0, 1);

impl Datapath {
    /// Attaches `from_container` to the ingress of a host veth.
    pub fn attach_container(&mut self, ifindex: u32) -> anyhow::Result<()> {
        self.attach_tc("from_container", ifindex, TcAttachType::Ingress)
    }

    /// Attaches `to_remote` to the egress of an atl-tx device.
    pub fn attach_tx(&mut self, ifindex: u32) -> anyhow::Result<()> {
        self.attach_tc("to_remote", ifindex, TcAttachType::Egress)
    }

    /// Attaches the decapsulation program to the ingress of a WireGuard device or
    /// a trusted underlay interface.
    pub fn attach_backbone(&mut self, ifindex: u32) -> anyhow::Result<()> {
        let program = if has_ethernet_header(ifindex)? { "from_underlay" } else { "from_wireguard" };
        self.attach_tc(program, ifindex, TcAttachType::Ingress)
    }

    /// Attaches the socket load balancer to a cgroup v2 directory, normally the
    /// root, which covers containers and host processes.
    pub fn attach_cgroup(&mut self, path: &Path) -> anyhow::Result<()> {
        let context = || format!("cgroup {}", path.display());
        let cgroup = fs::File::open(path).with_context(context)?;
        let id = cgroup.metadata().with_context(context)?.ino();
        for (program, hook) in CGROUP_HOOKS {
            let pin = self.links.join(format!("cgroup{id}_{hook}"));
            replace(&pin, self.program(program)?, CgroupSockAddr::attach_to_link, CgroupSockAddr::take_link, |p| {
                // The mode is one of legacy attachments; links always allow several programs.
                p.attach(&cgroup, CgroupAttachMode::Single)
            })
            .with_context(|| format!("attach {program} to {}", path.display()))?;
        }
        Ok(())
    }

    /// Removes the programs of an interface; call it when the interface is
    /// deleted, so its pinned links do not pile up.
    pub fn detach(&mut self, ifindex: u32) -> anyhow::Result<()> {
        for direction in [TcAttachType::Ingress, TcAttachType::Egress] {
            let pin = tc_pin(&self.links, ifindex, direction);
            match sys::open_pinned(&pin, 0) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                link => {
                    sys::detach_link(&link?)?;
                    fs::remove_file(pin)?;
                }
            }
        }
        detach_clsact(ifindex)
    }

    /// Uses TCX (kernel 6.6+) and falls back to a clsact filter.
    fn attach_tc(&mut self, program: &str, ifindex: u32, direction: TcAttachType) -> anyhow::Result<()> {
        let pin = tc_pin(&self.links, ifindex, direction);
        let program_name = program;
        let program: &mut SchedClassifier = self.program(program)?;
        replace(&pin, program, SchedClassifier::attach_to_link, SchedClassifier::take_link, |p| {
            p.attach(ifindex, TcAttach::Tcx { attach_type: direction, order: LinkOrder::default() })
        })
        .or_else(|e| match e.downcast_ref().and_then(os_error) {
            // Kernels without TCX do not know the attach type.
            Some(libc::EINVAL) => attach_clsact(program, ifindex, direction),
            _ => Err(e),
        })
        .with_context(|| format!("attach {program_name} to interface {ifindex}"))
    }

    pub(crate) fn program<'a, P>(&'a mut self, name: &str) -> anyhow::Result<&'a mut P>
    where
        &'a mut P: TryFrom<&'a mut aya::programs::Program, Error = ProgramError>,
    {
        let program = self.programs.program_mut(name).with_context(|| format!("no program {name}"))?;
        Ok(program.try_into()?)
    }
}

pub(crate) fn tc_pin(links: &Path, ifindex: u32, direction: TcAttachType) -> PathBuf {
    links.join(match direction {
        TcAttachType::Ingress => format!("tc{ifindex}_ingress"),
        TcAttachType::Egress => format!("tc{ifindex}_egress"),
    })
}

/// Whether frames of the interface start with an Ethernet header; L3 devices
/// such as WireGuard have neither that nor a hardware address.
fn has_ethernet_header(ifindex: u32) -> anyhow::Result<bool> {
    // getifaddrs lists devices without hardware address and missing ones alike.
    if_indextoname(ifindex).with_context(|| format!("interface {ifindex}"))?;
    Ok(getifaddrs()?
        .filter_map(|i| i.address?.as_link_addr().copied())
        .any(|link| link.ifindex() == ifindex as usize && link.halen() != 0))
}

/// Swaps the program into the link pinned at `pin`, or attaches a new link and
/// pins it when there is none or the old one lost its target (a deleted
/// interface whose index was reused).
fn replace<P, Id, L>(
    pin: &Path,
    program: &mut P,
    update: impl FnOnce(&mut P, L) -> Result<Id, ProgramError>,
    take: impl FnOnce(&mut P, Id) -> Result<L, ProgramError>,
    attach: impl FnOnce(&mut P) -> Result<Id, ProgramError>,
) -> anyhow::Result<()>
where
    L: TryFrom<FdLink>,
    FdLink: TryFrom<L, Error = LinkError>,
{
    if let Ok(old) = PinnedLink::from_pin(pin) {
        if let Ok(link) = L::try_from(old.into())
            && let Ok(id) = update(program, link)
        {
            // Closes only the descriptor, the pin keeps the link.
            take(program, id)?;
            return Ok(());
        }
        fs::remove_file(pin)?;
    }
    let id = attach(program)?;
    FdLink::try_from(take(program, id)?)?.pin(pin)?;
    Ok(())
}

/// Attaches the filter, or swaps its program atomically if it exists.
pub(crate) fn attach_clsact(
    program: &mut SchedClassifier,
    ifindex: u32,
    direction: TcAttachType,
) -> anyhow::Result<()> {
    match tc::qdisc_add_clsact(ifindex) {
        Err(TcError::NetlinkError(e)) if e.raw_os_error() == Some(libc::EEXIST) => {}
        result => result?,
    }
    let id = match program.attach_to_link(clsact_filter(ifindex, direction)?) {
        Err(e) if os_error(&e) == Some(libc::ENOENT) => {
            let options = NlOptions { priority: FILTER_PRIORITY, handle: FILTER_HANDLE, classid: None };
            program.attach(ifindex, TcAttach::Netlink { parent: direction.into(), options })?
        }
        result => result?,
    };
    // Dropping the link would delete the filter.
    mem::forget(program.take_link(id)?);
    Ok(())
}

pub(crate) fn detach_clsact(ifindex: u32) -> anyhow::Result<()> {
    for direction in [TcAttachType::Ingress, TcAttachType::Egress] {
        if let Err(e) = clsact_filter(ifindex, direction)?.detach()
            // No filter, no interface or no clsact.
            && !matches!(os_error(&e), Some(libc::ENOENT | libc::ENODEV | libc::EINVAL))
        {
            return Err(e.into());
        }
    }
    Ok(())
}

fn clsact_filter(ifindex: u32, direction: TcAttachType) -> io::Result<SchedClassifierLink> {
    SchedClassifierLink::attached(ifindex, direction.into(), FILTER_PRIORITY, FILTER_HANDLE, None)
}

fn os_error(e: &ProgramError) -> Option<i32> {
    match e {
        ProgramError::SyscallError(e) => e.io_error.raw_os_error(),
        ProgramError::NetlinkError(e) | ProgramError::TcError(TcError::NetlinkError(e)) => e.raw_os_error(),
        _ => None,
    }
}

/// Unpins links whose interface or cgroup is gone.
pub(crate) fn sweep(links: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(links)? {
        let pin = entry?.path();
        let info = sys::open_pinned(&pin, 0).and_then(|link| sys::link_info(&link));
        let info = info.with_context(|| format!("link {}", pin.display()))?;
        // SAFETY: the link type selects the union field, which is plain data.
        let dead = unsafe {
            (info.type_ == bpf_link_type::BPF_LINK_TYPE_TCX as u32 && info.__bindgen_anon_1.tcx.ifindex == 0)
                || (info.type_ == bpf_link_type::BPF_LINK_TYPE_CGROUP as u32
                    && info.__bindgen_anon_1.cgroup.cgroup_id == 0)
        };
        if dead {
            fs::remove_file(pin)?;
        }
    }
    Ok(())
}
