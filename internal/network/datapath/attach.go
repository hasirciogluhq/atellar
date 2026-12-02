package datapath

import (
	"errors"
	"fmt"
	"net"
	"os"
	"path/filepath"

	"github.com/cilium/ebpf"
	"github.com/cilium/ebpf/link"
	"golang.org/x/sys/unix"
)

// Programs stay attached when the agent exits: TCX and cgroup links are
// pinned under the links directory, clsact filters live with their device.
// Attaching again swaps the program atomically.

// AttachContainer attaches from_container to the ingress of a host veth.
func (d *Datapath) AttachContainer(ifindex int) error {
	return d.attachTC(d.container.FromContainer, ifindex, true)
}

// AttachTx attaches to_remote to the egress of an atl-tx device.
func (d *Datapath) AttachTx(ifindex int) error {
	return d.attachTC(d.backbone.ToRemote, ifindex, false)
}

// AttachBackbone attaches the decapsulation program to the ingress of a
// WireGuard device or a trusted underlay interface.
func (d *Datapath) AttachBackbone(ifindex int) error {
	iface, err := net.InterfaceByIndex(ifindex)
	if err != nil {
		return err
	}
	prog := d.backbone.FromUnderlay
	if len(iface.HardwareAddr) == 0 { // L3 device without link-layer header
		prog = d.backbone.FromWireguard
	}
	return d.attachTC(prog, ifindex, true)
}

// AttachCgroup attaches the socket load balancer to a cgroup v2 directory,
// normally the root, which covers containers and host processes.
func (d *Datapath) AttachCgroup(path string) error {
	var st unix.Stat_t
	if err := unix.Stat(path, &st); err != nil {
		return fmt.Errorf("cgroup %s: %w", path, err)
	}
	for _, h := range []struct {
		prog   *ebpf.Program
		attach ebpf.AttachType
	}{
		{d.sock.Connect4, ebpf.AttachCGroupInet4Connect},
		{d.sock.Connect6, ebpf.AttachCGroupInet6Connect},
		{d.sock.Sendmsg4, ebpf.AttachCGroupUDP4Sendmsg},
		{d.sock.Sendmsg6, ebpf.AttachCGroupUDP6Sendmsg},
		{d.sock.Recvmsg4, ebpf.AttachCGroupUDP4Recvmsg},
		{d.sock.Recvmsg6, ebpf.AttachCGroupUDP6Recvmsg},
		{d.sock.Getpeername4, ebpf.AttachCgroupInet4GetPeername},
		{d.sock.Getpeername6, ebpf.AttachCgroupInet6GetPeername},
	} {
		pin := filepath.Join(d.links, fmt.Sprintf("cgroup%d_%s", st.Ino, h.attach))
		err := replace(pin, h.prog, func() (link.Link, error) {
			return link.AttachCgroup(link.CgroupOptions{Path: path, Attach: h.attach, Program: h.prog})
		})
		if err != nil {
			return fmt.Errorf("attach %s to %s: %w", h.attach, path, err)
		}
	}
	return nil
}

// Detach removes the programs of an interface; call it when the interface is
// deleted, so its pinned links do not pile up.
func (d *Datapath) Detach(ifindex int) error {
	for _, ingress := range []bool{true, false} {
		pin := tcPin(d.links, ifindex, ingress)
		l, err := link.LoadPinnedLink(pin, nil)
		if errors.Is(err, os.ErrNotExist) {
			continue
		}
		if err != nil {
			return err
		}
		if err := errors.Join(l.Unpin(), l.Close()); err != nil {
			return err
		}
	}
	return detachClsact(ifindex)
}

func tcPin(dir string, ifindex int, ingress bool) string {
	if ingress {
		return filepath.Join(dir, fmt.Sprintf("tc%d_ingress", ifindex))
	}
	return filepath.Join(dir, fmt.Sprintf("tc%d_egress", ifindex))
}

// attachTC uses TCX (kernel 6.6+) and falls back to a clsact filter.
func (d *Datapath) attachTC(prog *ebpf.Program, ifindex int, ingress bool) error {
	at := ebpf.AttachTCXEgress
	if ingress {
		at = ebpf.AttachTCXIngress
	}
	err := replace(tcPin(d.links, ifindex, ingress), prog, func() (link.Link, error) {
		return link.AttachTCX(link.TCXOptions{Interface: ifindex, Program: prog, Attach: at})
	})
	if errors.Is(err, ebpf.ErrNotSupported) {
		err = attachClsact(ifindex, prog, ingress)
	}
	if err != nil {
		return fmt.Errorf("attach %s to interface %d: %w", prog, ifindex, err)
	}
	return nil
}

// replace swaps prog into the link pinned at pin, or attaches a new link and
// pins it when there is none or the old one lost its target (a deleted
// interface whose index was reused).
func replace(pin string, prog *ebpf.Program, attach func() (link.Link, error)) error {
	if l, err := link.LoadPinnedLink(pin, nil); err == nil {
		if l.Update(prog) == nil {
			return l.Close()
		}
		if err := errors.Join(l.Unpin(), l.Close()); err != nil {
			return err
		}
	}
	l, err := attach()
	if err != nil {
		return err
	}
	return errors.Join(l.Pin(pin), l.Close())
}

// sweepLinks unpins links whose interface or cgroup is gone.
func sweepLinks(dir string) error {
	pins, err := os.ReadDir(dir)
	if err != nil {
		return err
	}
	for _, p := range pins {
		l, err := link.LoadPinnedLink(filepath.Join(dir, p.Name()), nil)
		if err != nil {
			return err
		}
		info, err := l.Info()
		if err == nil {
			tcx, cg := info.TCX(), info.Cgroup()
			if (tcx != nil && tcx.Ifindex == 0) || (cg != nil && cg.CgroupId == 0) {
				err = l.Unpin()
			}
		}
		if err := errors.Join(err, l.Close()); err != nil {
			return err
		}
	}
	return nil
}
