package cli

import (
	"connectrpc.com/connect"
	"context"
	"fmt"
	"io"
	"reflect"
	"strconv"
	"strings"
	"text/tabwriter"
	"time"

	"github.com/spf13/cobra"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/reflect/protoreflect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
)

// kind is one API kind as a CLI noun. Its standard verbs (list, get,
// watch, delete) call the generated client by method name, since every
// kind's service follows the same naming: List<Plural>, Get<Singular>,
// Watch<Plural>, Delete<Singular>.
type kind struct {
	noun       string // CLI noun, e.g. "deployments"
	singular   string // method stem, e.g. "Deployment"
	plural     string // method stem, e.g. "Deployments"
	namespaced bool
	service    func(*client.Client) any
	columns    []string
	row        func(proto.Message) []string
	// verbs are the kind's own commands (create, scale, ...).
	verbs []func(*env, *kind) *cobra.Command
	// std limits the standard verbs for kinds whose service lacks some;
	// nil means list, get, watch and delete.
	std []string
}

// call invokes a generated client method with a request message and
// returns the response message.
func (k *kind) call(e *env, ctx context.Context, method string, req proto.Message) (proto.Message, error) {
	c, err := e.client()
	if err != nil {
		return nil, err
	}
	res, err := invoke(ctx, k.service(c), method, req)
	if err != nil {
		return nil, err
	}
	return res.Elem().FieldByName("Msg").Interface().(proto.Message), nil
}

// invoke calls a generated client method, method(ctx, connect.Request{Msg:
// req}), and returns its result (a response or a stream).
func invoke(ctx context.Context, svc any, method string, req proto.Message) (reflect.Value, error) {
	m := reflect.ValueOf(svc).MethodByName(method)
	if !m.IsValid() {
		panic(fmt.Sprintf("cli: %T has no method %s", svc, method))
	}
	r := reflect.New(m.Type().In(1).Elem()) // *connect.Request[T]
	r.Elem().FieldByName("Msg").Set(reflect.ValueOf(req))
	out := m.Call([]reflect.Value{reflect.ValueOf(ctx), r})
	err, _ := out[1].Interface().(error)
	return out[0], err
}

func (e *env) kindCmd(k *kind) *cobra.Command {
	cmd := &cobra.Command{Use: k.noun, Short: "Manage " + strings.ReplaceAll(k.noun, "-", " ")}
	std := map[string]func(*kind) *cobra.Command{"list": e.listCmd, "get": e.getCmd, "watch": e.watchCmd, "delete": e.deleteCmd}
	verbs := k.std
	if verbs == nil {
		verbs = []string{"list", "get", "watch", "delete"}
	}
	for _, v := range verbs {
		cmd.AddCommand(std[v](k))
	}
	for _, v := range k.verbs {
		cmd.AddCommand(v(e, k))
	}
	return cmd
}

// scope adds -n to namespaced kinds.
func (k *kind) scope(cmd *cobra.Command, ns *string) {
	if k.namespaced {
		cmd.Flags().StringVarP(ns, "namespace", "n", "", "namespace")
	}
}

func (e *env) listCmd(k *kind) *cobra.Command {
	var ns, selector string
	cmd := &cobra.Command{
		Use: "list", Short: "List " + k.noun, Args: cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			res, err := k.call(e, cmd.Context(), "List"+k.plural, &v1.ListRequest{Namespace: ns, LabelSelector: selector})
			if err != nil {
				return err
			}
			return e.print(k, items(res)...)
		},
	}
	k.scope(cmd, &ns)
	cmd.Flags().StringVarP(&selector, "selector", "l", "", "label selector (k=v,k2=v2)")
	return cmd
}

func (e *env) getCmd(k *kind) *cobra.Command {
	var ns string
	cmd := &cobra.Command{
		Use: "get NAME", Short: "Show one of the " + k.noun, Args: cobra.ExactArgs(1),
		RunE: func(cmd *cobra.Command, args []string) error {
			res, err := k.call(e, cmd.Context(), "Get"+k.singular, &v1.GetRequest{Namespace: ns, Name: args[0]})
			if err != nil {
				return err
			}
			return e.printJSON(res)
		},
	}
	k.scope(cmd, &ns)
	return cmd
}

func (e *env) deleteCmd(k *kind) *cobra.Command {
	var ns string
	cmd := &cobra.Command{
		Use: "delete NAME...", Short: "Delete " + k.noun, Args: cobra.MinimumNArgs(1),
		RunE: func(cmd *cobra.Command, args []string) error {
			for _, name := range args {
				if _, err := k.call(e, cmd.Context(), "Delete"+k.singular, &v1.DeleteRequest{Namespace: ns, Name: name}); err != nil {
					return err
				}
				fmt.Fprintf(e.out, "%s deleted\n", name)
			}
			return nil
		},
	}
	k.scope(cmd, &ns)
	return cmd
}

// watchCmd prints the current objects, then every change, until stopped.
func (e *env) watchCmd(k *kind) *cobra.Command {
	var ns, selector string
	cmd := &cobra.Command{
		Use: "watch", Short: "Watch " + k.noun + " change", Args: cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			c, err := e.client()
			if err != nil {
				return err
			}
			ctx, cancel := signalContext()
			defer cancel()
			stream, err := invoke(ctx, k.service(c), "Watch"+k.plural, &v1.WatchRequest{Namespace: ns, LabelSelector: selector})
			if err != nil {
				return err
			}
			t := tabwriter.NewWriter(e.out, 0, 4, 2, ' ', 0)
			fmt.Fprintln(t, "EVENT\t"+strings.Join(k.columns, "\t"))
			for stream.MethodByName("Receive").Call(nil)[0].Bool() {
				ev := stream.MethodByName("Msg").Call(nil)[0].Interface().(proto.Message).ProtoReflect()
				typ := v1.EventType(ev.Get(ev.Descriptor().Fields().ByName("type")).Enum())
				if typ == v1.EventType_EVENT_TYPE_SYNCED {
					continue
				}
				obj := ev.Get(ev.Descriptor().Fields().ByName("object")).Message().Interface()
				fmt.Fprintln(t, strings.TrimPrefix(typ.String(), "EVENT_TYPE_")+"\t"+strings.Join(k.row(obj), "\t"))
				t.Flush()
			}
			if err, _ := stream.MethodByName("Err").Call(nil)[0].Interface().(error); err != nil && ctx.Err() == nil {
				return err
			}
			return nil
		},
	}
	k.scope(cmd, &ns)
	cmd.Flags().StringVarP(&selector, "selector", "l", "", "label selector (k=v,k2=v2)")
	return cmd
}

// items returns the repeated "items" field of a List response.
func items(res proto.Message) []proto.Message {
	r := res.ProtoReflect()
	list := r.Get(r.Descriptor().Fields().ByName("items")).List()
	out := make([]proto.Message, list.Len())
	for i := range out {
		out[i] = list.Get(i).Message().Interface()
	}
	return out
}

// print writes objects as a table, or as JSON with -o json.
func (e *env) print(k *kind, objs ...proto.Message) error {
	if e.output == "json" {
		for _, o := range objs {
			if err := e.printJSON(o); err != nil {
				return err
			}
		}
		return nil
	}
	t := newTable(e.out, k.columns...)
	for _, o := range objs {
		t.row(k.row(o)...)
	}
	return t.flush()
}

func (e *env) printJSON(m proto.Message) error {
	b, err := protojson.MarshalOptions{Multiline: true, Indent: "  "}.Marshal(m)
	if err != nil {
		return err
	}
	_, err = fmt.Fprintln(e.out, string(b))
	return err
}

type table struct{ w *tabwriter.Writer }

func newTable(out io.Writer, columns ...string) *table {
	t := &table{w: tabwriter.NewWriter(out, 0, 4, 2, ' ', 0)}
	t.row(columns...)
	return t
}

func (t *table) row(cells ...string) { fmt.Fprintln(t.w, strings.Join(cells, "\t")) }
func (t *table) flush() error        { return t.w.Flush() }

// age formats how long ago a timestamp was, like "5m" or "3d".
func age(meta *v1.Meta) string {
	if meta.GetCreateTime() == nil {
		return ""
	}
	d := time.Since(meta.GetCreateTime().AsTime())
	switch {
	case d < time.Minute:
		return fmt.Sprintf("%ds", int(d.Seconds()))
	case d < time.Hour:
		return fmt.Sprintf("%dm", int(d.Minutes()))
	case d < 48*time.Hour:
		return fmt.Sprintf("%dh", int(d.Hours()))
	}
	return fmt.Sprintf("%dd", int(d.Hours()/24))
}

// enumName is an enum value as the CLI spells it (see parseEnum):
// RESTART_POLICY_ON_FAILURE -> on-failure.
func enumName(v protoreflect.Enum) string {
	d := v.Descriptor().Values().ByNumber(v.Number())
	if d == nil || v.Number() == 0 {
		return ""
	}
	name := string(d.Name())
	prefix := string(v.Descriptor().Values().Get(0).Name()) // FOO_UNSPECIFIED
	return strings.ToLower(strings.ReplaceAll(strings.TrimPrefix(name, strings.TrimSuffix(prefix, "UNSPECIFIED")), "_", "-"))
}

// kinds are the API kinds offered as nouns, in help order.
var kinds = []*kind{
	namespacesKind, clustersKind, nodesKind,
	containersKind, deploymentsKind, daemonSetsKind, jobsKind, cronJobsKind,
	servicesKind, ingressesKind, networkPoliciesKind, configsKind, secretsKind,
	segmentsKind, pathsKind, eventsKind,
	usersKind, rolesKind, roleBindingsKind, apiKeysKind, joinTokensKind,
}

// create sends a Create request and prints the created object.
func (e *env) create(ctx context.Context, k *kind, req proto.Message) error {
	res, err := k.call(e, ctx, "Create"+k.singular, req)
	if err != nil {
		return err
	}
	return e.print(k, res)
}

// update reads an object, changes it and writes it back; the server
// rejects the write if someone else changed it in between.
// update reads, changes and writes an object; a write that lost a race
// with another writer (status updates are frequent) starts over.
func update[T proto.Message](e *env, ctx context.Context, k *kind, ns, name string, change func(T) error) error {
	for {
		obj, err := k.call(e, ctx, "Get"+k.singular, &v1.GetRequest{Namespace: ns, Name: name})
		if err != nil {
			return err
		}
		if err := change(obj.(T)); err != nil {
			return err
		}
		res, err := k.call(e, ctx, "Update"+k.singular, obj)
		if connect.CodeOf(err) == connect.CodeAborted {
			continue
		}
		if err != nil {
			return err
		}
		return e.print(k, res)
	}
}

func fmtInt[T ~int32 | ~int64 | ~uint32](v T) string { return strconv.FormatInt(int64(v), 10) }

func fmtBool(b bool) string {
	if b {
		return "yes"
	}
	return "no"
}
