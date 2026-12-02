package cli

import (
	"fmt"
	"strings"
	"time"

	"connectrpc.com/connect"
	"github.com/spf13/cobra"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/client"
)

var usersKind = &kind{
	noun: "users", singular: "User", plural: "Users",
	service: func(c *client.Client) any { return c.Users },
	columns: []string{"NAME", "DISPLAY NAME", "DISABLED", "AGE"},
	row: func(m proto.Message) []string {
		u := m.(*v1.User)
		return []string{u.GetMeta().GetName(), u.GetDisplayName(), fmtBool(u.GetDisabled()), age(u.GetMeta())}
	},
	verbs: []func(*env, *kind) *cobra.Command{func(e *env, k *kind) *cobra.Command {
		var display string
		cmd := &cobra.Command{
			Use: "create NAME", Short: "Create a user; give it API keys and role bindings", Args: cobra.ExactArgs(1),
			RunE: func(cmd *cobra.Command, args []string) error {
				return e.create(cmd.Context(), k, &v1.CreateUserRequest{User: &v1.User{Meta: &v1.Meta{Name: args[0]}, DisplayName: display}})
			},
		}
		cmd.Flags().StringVar(&display, "display-name", "", "full name")
		return cmd
	}},
}

var rolesKind = &kind{
	noun: "roles", singular: "Role", plural: "Roles",
	service: func(c *client.Client) any { return c.Roles },
	columns: []string{"NAME", "BUILTIN", "SCOPES"},
	row: func(m proto.Message) []string {
		r := m.(*v1.Role)
		return []string{r.GetMeta().GetName(), fmtBool(r.GetBuiltin()), strings.Join(r.GetScopes(), ",")}
	},
	verbs: []func(*env, *kind) *cobra.Command{func(e *env, k *kind) *cobra.Command {
		var scopes []string
		cmd := &cobra.Command{
			Use: "create NAME", Short: "Create a role from scopes", Args: cobra.ExactArgs(1),
			RunE: func(cmd *cobra.Command, args []string) error {
				return e.create(cmd.Context(), k, &v1.CreateRoleRequest{Role: &v1.Role{Meta: &v1.Meta{Name: args[0]}, Scopes: scopes}})
			},
		}
		cmd.Flags().StringSliceVar(&scopes, "scope", nil, "scopes the role grants")
		return cmd
	}},
}

var roleBindingsKind = &kind{
	noun: "role-bindings", singular: "RoleBinding", plural: "RoleBindings",
	service: func(c *client.Client) any { return c.RoleBindings },
	columns: []string{"NAME", "SUBJECT", "ROLE", "NAMESPACE"},
	row: func(m proto.Message) []string {
		b := m.(*v1.RoleBinding)
		ns := b.GetScopeNamespace()
		if ns == "" {
			ns = "*"
		}
		return []string{b.GetMeta().GetName(), enumName(b.GetSubjectType()) + "/" + b.GetSubject(), b.GetRole(), ns}
	},
	verbs: []func(*env, *kind) *cobra.Command{func(e *env, k *kind) *cobra.Command {
		var user, automation, role, ns string
		cmd := &cobra.Command{
			Use: "create NAME", Short: "Grant a role to a user or automation", Args: cobra.ExactArgs(1),
			RunE: func(cmd *cobra.Command, args []string) error {
				b := &v1.RoleBinding{Meta: &v1.Meta{Name: args[0]}, Role: role, ScopeNamespace: ns}
				switch {
				case user != "" && automation == "":
					b.SubjectType, b.Subject = v1.SubjectType_SUBJECT_TYPE_USER, user
				case automation != "" && user == "":
					b.SubjectType, b.Subject = v1.SubjectType_SUBJECT_TYPE_AUTOMATION, automation
				default:
					return fmt.Errorf("give exactly one of --user and --automation")
				}
				return e.create(cmd.Context(), k, &v1.CreateRoleBindingRequest{RoleBinding: b})
			},
		}
		f := cmd.Flags()
		f.StringVar(&user, "user", "", "user to bind")
		f.StringVar(&automation, "automation", "", "automation to bind")
		f.StringVar(&role, "role", "", "role to grant")
		f.StringVar(&ns, "scope-namespace", "", "limit the grant to one namespace (default: all)")
		return cmd
	}},
}

var apiKeysKind = &kind{
	noun: "api-keys", singular: "ApiKey", plural: "ApiKeys",
	service: func(c *client.Client) any { return c.APIKeys },
	columns: []string{"NAME", "SUBJECT", "EXPIRES"},
	row: func(m proto.Message) []string {
		k := m.(*v1.ApiKey)
		return []string{k.GetMeta().GetName(), enumName(k.GetSubjectType()) + "/" + k.GetSubject(), k.GetExpireTime().AsTime().Format(time.DateOnly)}
	},
	verbs: []func(*env, *kind) *cobra.Command{func(e *env, k *kind) *cobra.Command {
		var user, automation string
		cmd := &cobra.Command{
			Use: "create", Short: "Create an API key for a user or an automation (shown once)", Args: cobra.NoArgs,
			RunE: func(cmd *cobra.Command, _ []string) error {
				key := &v1.ApiKey{}
				switch {
				case user != "" && automation == "":
					key.SubjectType, key.Subject = v1.SubjectType_SUBJECT_TYPE_USER, user
				case automation != "" && user == "":
					key.SubjectType, key.Subject = v1.SubjectType_SUBJECT_TYPE_AUTOMATION, automation
				default:
					return fmt.Errorf("give exactly one of --user and --automation")
				}
				res, err := k.call(e, cmd.Context(), "CreateApiKey", &v1.CreateApiKeyRequest{ApiKey: key})
				if err != nil {
					return err
				}
				_, err = fmt.Fprintln(e.out, res.(*v1.CreateApiKeyResponse).GetSecret())
				return err
			},
		}
		cmd.Flags().StringVar(&user, "user", "", "user the key belongs to")
		cmd.Flags().StringVar(&automation, "automation", "", "automation name the key belongs to")
		return cmd
	}},
}

var joinTokensKind = &kind{
	noun: "join-tokens", singular: "JoinToken", plural: "JoinTokens",
	service: func(c *client.Client) any { return c.JoinTokens },
	columns: []string{"NAME", "KIND", "CLUSTER", "USES", "EXPIRES"},
	row: func(m proto.Message) []string {
		t := m.(*v1.JoinToken)
		uses := fmtInt(t.GetUses())
		if t.GetMaxUses() > 0 {
			uses += "/" + fmtInt(t.GetMaxUses())
		}
		return []string{t.GetMeta().GetName(), enumName(t.GetKind()), t.GetCluster(), uses, t.GetExpireTime().AsTime().Local().Format(time.DateTime)}
	},
	verbs: []func(*env, *kind) *cobra.Command{func(e *env, k *kind) *cobra.Command {
		var typ, cluster string
		var ttl time.Duration
		var maxUses int32
		cmd := &cobra.Command{
			Use: "create", Short: "Create a token that admits a node or a cluster's Manager (shown once)", Args: cobra.NoArgs,
			RunE: func(cmd *cobra.Command, _ []string) error {
				kind, err := parseEnum[v1.JoinTokenKind](typ)
				if err != nil {
					return err
				}
				t := &v1.JoinToken{Kind: kind, Cluster: cluster, MaxUses: maxUses, ExpireTime: timestamppb.New(time.Now().Add(ttl))}
				res, err := k.call(e, cmd.Context(), "CreateJoinToken", &v1.CreateJoinTokenRequest{JoinToken: t})
				if err != nil {
					return err
				}
				r := res.(*v1.CreateJoinTokenResponse)
				join := "atellar agent join --manager <manager:7441>"
				if kind == v1.JoinTokenKind_JOIN_TOKEN_KIND_MANAGER {
					join = "atellar manager join --hub <hub:7440>"
				}
				_, err = fmt.Fprintf(e.out, "%s --token %s --ca-cert-hash %s\n", join, r.GetSecret(), r.GetCaCertHash())
				return err
			},
		}
		f := cmd.Flags()
		f.StringVar(&typ, "kind", "node", "node or manager")
		f.StringVar(&cluster, "cluster", "", "cluster the node or Manager joins")
		f.DurationVar(&ttl, "ttl", 24*time.Hour, "validity")
		f.Int32Var(&maxUses, "max-uses", 0, "uses before the token expires (0 = unlimited)")
		return cmd
	}},
}

func (e *env) whoamiCmd() *cobra.Command {
	return &cobra.Command{
		Use: "whoami", Short: "Show who the current API key belongs to", Args: cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			c, err := e.client()
			if err != nil {
				return err
			}
			res, err := c.APIKeys.WhoAmI(cmd.Context(), connect.NewRequest(&v1.WhoAmIRequest{}))
			if err != nil {
				return err
			}
			_, err = fmt.Fprintf(e.out, "%s/%s\nscopes: %s\n", enumName(res.Msg.GetSubjectType()), res.Msg.GetSubject(), strings.Join(res.Msg.GetScopes(), ", "))
			return err
		},
	}
}
