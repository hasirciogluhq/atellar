package cli

import (
	"strings"
	"time"

	"github.com/spf13/cobra"
	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
)

var segmentsKind = &kind{
	noun: "segments", singular: "Segment", plural: "Segments",
	service: func(c *client.Client) any { return c.Segments },
	std:     []string{"list", "get", "watch"},
	columns: []string{"NAME", "CLUSTER", "CIDR", "TRUSTED", "NODES"},
	row: func(m proto.Message) []string {
		s := m.(*v1.Segment)
		return []string{s.GetMeta().GetName(), s.GetCluster(), s.GetCidr(), fmtBool(s.GetTrusted()), strings.Join(s.GetNodes(), ",")}
	},
	verbs: []func(*env, *kind) *cobra.Command{func(e *env, k *kind) *cobra.Command {
		return &cobra.Command{
			Use:   "trust NAME true|false",
			Short: "Send traffic inside a segment without WireGuard (only for private networks you trust)",
			Args:  cobra.ExactArgs(2),
			RunE: func(cmd *cobra.Command, args []string) error {
				return update(e, cmd.Context(), k, "", args[0], func(s *v1.Segment) error {
					s.Trusted = args[1] == "true"
					return nil
				})
			},
		}
	}},
}

var pathsKind = &kind{
	noun: "paths", singular: "Path", plural: "Paths",
	service: func(c *client.Client) any { return c.Paths },
	std:     []string{"list", "get", "watch"},
	columns: []string{"NAME", "A", "B", "TYPE", "RELAY", "UP", "RTT"},
	row: func(m proto.Message) []string {
		p := m.(*v1.Path)
		rtt := ""
		if p.GetRttMicros() > 0 {
			rtt = (time.Duration(p.GetRttMicros()) * time.Microsecond).String()
		}
		return []string{p.GetMeta().GetName(), p.GetNodeA(), p.GetNodeB(), enumName(p.GetType()), p.GetRelay(), fmtBool(p.GetUp()), rtt}
	},
	verbs: []func(*env, *kind) *cobra.Command{func(e *env, k *kind) *cobra.Command {
		var pin, relay string
		var forbid []string
		var disabled, clear bool
		cmd := &cobra.Command{
			Use: "override NAME", Short: "Pin a path type or relay, forbid relays, or disable a path", Args: cobra.ExactArgs(1),
			RunE: func(cmd *cobra.Command, args []string) error {
				return update(e, cmd.Context(), k, "", args[0], func(p *v1.Path) error {
					if clear {
						p.Override = nil
						return nil
					}
					o := &v1.PathOverride{Relay: relay, ForbidRelays: forbid, Disabled: disabled}
					if pin != "" {
						t, err := parseEnum[v1.PathType](pin)
						if err != nil {
							return err
						}
						o.Pin = t
					}
					p.Override = o
					return nil
				})
			},
		}
		f := cmd.Flags()
		f.StringVar(&pin, "pin", "", "path type: underlay, wireguard-underlay, wireguard-direct or wireguard-relay")
		f.StringVar(&relay, "relay", "", "relay node to use")
		f.StringSliceVar(&forbid, "forbid-relay", nil, "relay nodes never to use")
		f.BoolVar(&disabled, "disable", false, "no traffic between the two nodes")
		f.BoolVar(&clear, "clear", false, "remove the override")
		return cmd
	}},
}

var eventsKind = &kind{
	noun: "events", singular: "Event", plural: "Events", namespaced: true,
	service: func(c *client.Client) any { return c.Events },
	std:     []string{"list", "watch"},
	columns: []string{"LAST", "TYPE", "REASON", "OBJECT", "COUNT", "MESSAGE"},
	row: func(m proto.Message) []string {
		ev := m.(*v1.Event)
		last := ""
		if t := ev.GetLastTime(); t != nil {
			last = t.AsTime().Local().Format("15:04:05")
		}
		return []string{last, ev.GetType(), ev.GetReason(), ev.GetObject(), fmtInt(ev.GetCount()), ev.GetMessage()}
	},
}
