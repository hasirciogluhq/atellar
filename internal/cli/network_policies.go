package cli

import (
	"fmt"
	"maps"
	"strings"

	"github.com/spf13/cobra"
	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
)

var networkPoliciesKind = &kind{
	noun: "network-policies", singular: "NetworkPolicy", plural: "NetworkPolicies", namespaced: true,
	service: func(c *client.Client) any { return c.NetworkPolicies },
	columns: []string{"NAMESPACE", "NAME", "SELECTOR", "INGRESS", "EGRESS", "AGE"},
	row: func(m proto.Message) []string {
		p := m.(*v1.NetworkPolicy)
		rules := func(restricted bool, n int) string {
			if !restricted {
				return "open"
			}
			return fmt.Sprintf("%d rules", n)
		}
		var sel []string
		for k, v := range p.GetSelector() {
			sel = append(sel, k+"="+v)
		}
		return []string{p.GetMeta().GetNamespace(), p.GetMeta().GetName(), strings.Join(sel, ","),
			rules(p.GetRestrictIngress(), len(p.GetIngress())), rules(p.GetRestrictEgress(), len(p.GetEgress())), age(p.GetMeta())}
	},
	verbs: []func(*env, *kind) *cobra.Command{func(e *env, k *kind) *cobra.Command {
		var ns string
		var selector, ingress, egress []string
		var restrictIn, restrictOut bool
		cmd := &cobra.Command{
			Use:   "create NAME",
			Short: "Restrict traffic of containers in a Default namespace",
			Long: `Restrict traffic of the containers matching --selector. Each --allow-from
or --allow-to is one rule: comma-separated items of namespace:k=v (peer
namespaces by label), label:k=v (peer containers), cidr:PREFIX, and
port:tcp/80 or port:udp/53. A rule without peers allows every peer; one
without ports allows every port. Giving a rule restricts that direction.`,
			Args: cobra.ExactArgs(1),
			RunE: func(cmd *cobra.Command, args []string) error {
				p := &v1.NetworkPolicy{Meta: &v1.Meta{Name: args[0], Namespace: ns}, RestrictIngress: restrictIn || len(ingress) > 0, RestrictEgress: restrictOut || len(egress) > 0}
				var err error
				if p.Selector, err = parseMap(selector); err != nil {
					return err
				}
				for _, r := range ingress {
					rule, err := parseRule(r)
					if err != nil {
						return err
					}
					p.Ingress = append(p.Ingress, rule)
				}
				for _, r := range egress {
					rule, err := parseRule(r)
					if err != nil {
						return err
					}
					p.Egress = append(p.Egress, rule)
				}
				return e.create(cmd.Context(), k, &v1.CreateNetworkPolicyRequest{NetworkPolicy: p})
			},
		}
		k.scope(cmd, &ns)
		f := cmd.Flags()
		f.StringSliceVar(&selector, "selector", nil, "containers the policy applies to, k=v (empty: all in the namespace)")
		f.StringArrayVar(&ingress, "allow-from", nil, "ingress rule (repeatable)")
		f.StringArrayVar(&egress, "allow-to", nil, "egress rule (repeatable)")
		f.BoolVar(&restrictIn, "deny-ingress", false, "restrict ingress even without rules (deny all)")
		f.BoolVar(&restrictOut, "deny-egress", false, "restrict egress even without rules (deny all)")
		return cmd
	}},
}

// parseRule reads namespace:k=v,label:k=v,cidr:P,port:tcp/80 items.
func parseRule(s string) (*v1.PolicyRule, error) {
	r := &v1.PolicyRule{}
	peer := &v1.PolicyPeer{}
	for item := range strings.SplitSeq(s, ",") {
		typ, arg, _ := strings.Cut(item, ":")
		switch typ {
		case "namespace", "label":
			m, err := parseMap([]string{arg})
			if err != nil {
				return nil, err
			}
			dst := &peer.Selector
			if typ == "namespace" {
				dst = &peer.NamespaceSelector
			}
			if *dst == nil {
				*dst = map[string]string{}
			}
			maps.Copy(*dst, m)
		case "cidr":
			r.Peers = append(r.Peers, &v1.PolicyPeer{Cidr: arg})
		case "port":
			proto, port, ok := strings.Cut(arg, "/")
			if !ok {
				return nil, fmt.Errorf("port %q: want tcp/PORT or udp/PORT", arg)
			}
			pp := &v1.PolicyPort{}
			var err error
			if pp.Protocol, err = parseEnum[v1.Protocol](proto); err != nil {
				return nil, err
			}
			if pp.Port, err = parseInt32(port); err != nil {
				return nil, err
			}
			r.Ports = append(r.Ports, pp)
		default:
			return nil, fmt.Errorf("rule item %q: want namespace:, label:, cidr: or port:", item)
		}
	}
	if peer.Selector != nil || peer.NamespaceSelector != nil {
		r.Peers = append(r.Peers, peer)
	}
	return r, nil
}
