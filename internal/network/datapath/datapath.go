// Package datapath loads the eBPF data plane (bpf/), keeps its maps pinned in
// bpffs, attaches its programs and fills its maps.
package datapath

import (
	"errors"
	"fmt"
	"net"
	"net/netip"
	"os"
	"path/filepath"

	"github.com/cilium/ebpf"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

//go:generate go tool bpf2go -cflags "-O2 -g -Wall -Werror -mcpu=v3" -target bpfel -no-global-types -type endpoint -type flow_record -type reason -type flow_kind container ../../../bpf/container.c -- -I../../../bpf/include
//go:generate go tool bpf2go -cflags "-O2 -g -Wall -Werror -mcpu=v3" -target bpfel -no-global-types -type vrf -type remote_key -type route -type node -type path_type backbone ../../../bpf/backbone.c -- -I../../../bpf/include
//go:generate go tool bpf2go -cflags "-O2 -g -Wall -Werror -mcpu=v3" -target bpfel -no-global-types -type svc_key -type svc_value sock ../../../bpf/sock.c -- -I../../../bpf/include

// mapsVersion is the layout version of the pinned maps. Bump it whenever a key
// or value layout in bpf/include/maps.h changes: Open then replaces the pinned
// maps with new, empty ones.
const mapsVersion = 1

// DefaultDomain is the routing domain shared by all Default namespaces.
const DefaultDomain = 1

// DomainID is the routing domain of a namespace: DefaultDomain for every
// Default namespace, the namespace ID for a Private one (never equal to
// DefaultDomain, which is the system namespace's own ID).
func DomainID(ns *v1.Namespace) uint32 {
	if ns.GetNetworkType() == v1.NetworkType_NETWORK_TYPE_PRIVATE {
		return ns.GetNamespaceId()
	}
	return DefaultDomain
}

// HostMAC is the MAC of every host veth and atl-tx device. Decapsulated
// Default domain packets are addressed to it when they re-enter the stack.
var HostMAC = net.HardwareAddr{0x02, 0xa7, 0xe1, 0x00, 0x00, 0x01}

// PinDir is where a node pins the datapath maps and links; the agent owns
// them, DNS reads endpoints_local from there.
const PinDir = "/sys/fs/bpf/atellar"

// Datapath is the loaded data plane of a node.
type Datapath struct {
	container containerObjects
	backbone  backboneObjects
	sock      sockObjects
	links     string
}

func mapDir(pinDir string) string {
	return filepath.Join(pinDir, fmt.Sprintf("maps-v%d", mapsVersion))
}

// Open loads the programs with the maps pinned under pinDir
// (/sys/fs/bpf/atellar on a node), so an agent restart keeps all state.
// backboneIP is the node's backbone address, the source of encapsulated
// packets. Maps of an older layout version are replaced by empty ones; fill
// them before attaching, attached programs keep the old maps until then.
func Open(pinDir string, backboneIP netip.Addr) (*Datapath, error) {
	if !backboneIP.Is4() {
		return nil, fmt.Errorf("backbone IP %s is not IPv4", backboneIP)
	}
	maps := mapDir(pinDir)
	d := &Datapath{links: filepath.Join(pinDir, "links")}
	for _, dir := range []string{maps, d.links} {
		if err := os.MkdirAll(dir, 0o700); err != nil {
			return nil, err
		}
	}
	backbone, err := loadBackbone()
	if err != nil {
		return nil, err
	}
	if err := backbone.Variables[backboneVarBackboneIp].Set(backboneIP.As4()); err != nil {
		return nil, err
	}
	opts := &ebpf.CollectionOptions{Maps: ebpf.MapOptions{PinPath: maps}}
	err = errors.Join(
		loadContainerObjects(&d.container, opts),
		backbone.LoadAndAssign(&d.backbone, opts),
		loadSockObjects(&d.sock, opts),
	)
	// Old maps stay until the new programs load, so a failed upgrade keeps them.
	if err == nil {
		err = errors.Join(removeOldMaps(pinDir, maps), sweepLinks(d.links))
	}
	if err != nil {
		d.Close()
		return nil, fmt.Errorf("load datapath: %w", err)
	}
	return d, nil
}

func removeOldMaps(pinDir, current string) error {
	dirs, err := filepath.Glob(filepath.Join(pinDir, "maps-v*"))
	if err != nil {
		return err
	}
	for _, dir := range dirs {
		if dir != current {
			if err := os.RemoveAll(dir); err != nil {
				return err
			}
		}
	}
	return nil
}

// Close releases the loaded objects. Pinned maps and attached programs stay.
func (d *Datapath) Close() error {
	return errors.Join(d.container.Close(), d.backbone.Close(), d.sock.Close())
}
