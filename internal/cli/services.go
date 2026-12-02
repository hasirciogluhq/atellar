package cli

import (
	"fmt"
	"strings"

	"github.com/spf13/cobra"
	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
)

var servicesKind = &kind{
	noun: "services", singular: "Service", plural: "Services", namespaced: true,
	service: func(c *client.Client) any { return c.Services },
	columns: []string{"NAMESPACE", "NAME", "MODE", "IPV4", "IPV6", "PORTS", "READY", "AGE"},
	row: func(m proto.Message) []string {
		s := m.(*v1.Service)
		var ports []string
		for _, p := range s.GetPorts() {
			ports = append(ports, fmt.Sprintf("%d:%d/%s", p.GetPort(), p.GetTargetPort(), enumName(p.GetProtocol())))
		}
		return []string{s.GetMeta().GetNamespace(), s.GetMeta().GetName(), enumName(s.GetMode()), s.GetStatus().GetIpv4(), s.GetStatus().GetIpv6(),
			strings.Join(ports, ","), fmtInt(s.GetStatus().GetReadyBackends()), age(s.GetMeta())}
	},
	verbs: []func(*env, *kind) *cobra.Command{func(e *env, k *kind) *cobra.Command {
		var ns, mode string
		var selector, ports []string
		cmd := &cobra.Command{
			Use: "create NAME", Short: "Give ready containers matching a selector one name", Args: cobra.ExactArgs(1),
			RunE: func(cmd *cobra.Command, args []string) error {
				svc := &v1.Service{Meta: &v1.Meta{Name: args[0], Namespace: ns}}
				var err error
				if svc.Selector, err = parseMap(selector); err != nil {
					return err
				}
				if svc.Mode, err = parseEnum[v1.ServiceMode](mode); err != nil {
					return err
				}
				for _, p := range ports {
					sp, err := parseServicePort(p)
					if err != nil {
						return err
					}
					svc.Ports = append(svc.Ports, sp)
				}
				return e.create(cmd.Context(), k, &v1.CreateServiceRequest{Service: svc})
			},
		}
		k.scope(cmd, &ns)
		cmd.Flags().StringSliceVar(&selector, "selector", nil, "container labels k=v")
		cmd.Flags().StringArrayVar(&ports, "port", nil, "[NAME:]PORT[:TARGET][/udp] (repeatable)")
		cmd.Flags().StringVar(&mode, "mode", "vip", "vip (stable service IPs) or dns (names resolve to the backends)")
		return cmd
	}},
}

// parseServicePort reads [NAME:]PORT[:TARGET][/udp].
func parseServicePort(s string) (*v1.ServicePort, error) {
	spec, proto, _ := strings.Cut(s, "/")
	p := &v1.ServicePort{Protocol: v1.Protocol_PROTOCOL_TCP}
	if proto != "" {
		var err error
		if p.Protocol, err = parseEnum[v1.Protocol](proto); err != nil {
			return nil, err
		}
	}
	parts := strings.Split(spec, ":")
	if _, err := parseInt32(parts[0]); err != nil {
		p.Name, parts = parts[0], parts[1:]
	}
	if len(parts) == 0 || len(parts) > 2 {
		return nil, fmt.Errorf("port %q: want [NAME:]PORT[:TARGET][/udp]", s)
	}
	var err error
	if p.Port, err = parseInt32(parts[0]); err != nil {
		return nil, fmt.Errorf("port %q: %w", s, err)
	}
	p.TargetPort = p.Port
	if len(parts) == 2 {
		if p.TargetPort, err = parseInt32(parts[1]); err != nil {
			return nil, fmt.Errorf("port %q: %w", s, err)
		}
	}
	return p, nil
}
