//go:build !linux

package nft

import "errors"

func Apply(State) error { return errors.ErrUnsupported }

func Delete() error { return errors.ErrUnsupported }
