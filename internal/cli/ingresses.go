package cli

import (
	"github.com/spf13/cobra"
	"google.golang.org/protobuf/proto"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
)

var ingressesKind = &kind{
	noun: "ingresses", singular: "Ingress", plural: "Ingresses", namespaced: true,
	service: func(c *client.Client) any { return c.Ingresses },
	columns: []string{"NAMESPACE", "NAME", "PROTOCOL", "HOST", "PATH", "PORT", "SERVICE", "CERT", "AGE"},
	row: func(m proto.Message) []string {
		i := m.(*v1.Ingress)
		return []string{i.GetMeta().GetNamespace(), i.GetMeta().GetName(), enumName(i.GetProtocol()), i.GetHost(), i.GetPath(), fmtInt(i.GetPort()),
			i.GetService() + ":" + fmtInt(i.GetServicePort()), fmtBool(i.GetStatus().GetCertificateReady()), age(i.GetMeta())}
	},
	verbs: []func(*env, *kind) *cobra.Command{func(e *env, k *kind) *cobra.Command {
		var ns, protocol string
		in := &v1.Ingress{}
		cmd := &cobra.Command{
			Use: "create NAME", Short: "Publish a Service through the ingress nodes", Args: cobra.ExactArgs(1),
			Long: `Publish a Service through the ingress nodes: HTTPS by host and path
(certificates from Let's Encrypt), or a public TCP port with --protocol tcp.`,
			RunE: func(cmd *cobra.Command, args []string) error {
				in.Meta = &v1.Meta{Name: args[0], Namespace: ns}
				var err error
				if in.Protocol, err = parseEnum[v1.IngressProtocol](protocol); err != nil {
					return err
				}
				return e.create(cmd.Context(), k, &v1.CreateIngressRequest{Ingress: in})
			},
		}
		k.scope(cmd, &ns)
		f := cmd.Flags()
		f.StringVar(&protocol, "protocol", "http", "http or tcp")
		f.StringVar(&in.Host, "host", "", "http: host name")
		f.StringVar(&in.Path, "path", "/", "http: path prefix")
		f.Int32Var(&in.Port, "port", 0, "tcp: public port on the ingress nodes")
		f.StringVar(&in.Service, "service", "", "backend Service")
		f.Int32Var(&in.ServicePort, "service-port", 0, "backend Service port")
		f.BoolVar(&in.ProxyProtocol, "proxy-protocol", false, "tcp: send a PROXY protocol v2 header")
		f.Int32Var(&in.TimeoutSeconds, "timeout", 0, "idle timeout in seconds (0 = default)")
		return cmd
	}},
}
