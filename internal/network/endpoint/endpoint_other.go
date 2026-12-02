//go:build !linux

package endpoint

import (
	"errors"
	"net/netip"
)

func EnsureDomain(Domain) (Links, error) { return Links{}, errors.ErrUnsupported }

func SetRemote(uint32, []netip.Prefix) error { return errors.ErrUnsupported }

func RemoveDomain(uint32) error { return errors.ErrUnsupported }

func AddContainer(Container) (int, error) { return 0, errors.ErrUnsupported }

func RemoveContainer(string) error { return errors.ErrUnsupported }

func List() (map[uint32]uint16, []string, error) { return nil, nil, errors.ErrUnsupported }

func NewNetNS(string) (string, error) { return "", errors.ErrUnsupported }

func DeleteNetNS(string) error { return errors.ErrUnsupported }
