# API

The Hub's API is the same one the CLI uses, and it is how other software (a hosting panel, billing,
CI) drives Atellar. It is defined in protobuf in [`api/atellar/v1`](../api/atellar/v1) and served by
the Hub on its listen address (TCP 7440) over TLS in three protocols at once:

- **gRPC**: generate a client for any language from the protos (`protoc` or `buf`).
- **Connect**: plain HTTP `POST /atellar.v1.<Service>/<Method>` with a JSON body; works with `curl`.
- **gRPC-Web**: for browsers.

There is no other HTTP API.

## Services

One service per kind: `NamespaceService`, `ClusterService`, `NodeService`, `ContainerService`,
`DeploymentService`, `DaemonSetService`, `JobService`, `CronJobService`, `ServiceService`,
`IngressService`, `NetworkPolicyService`, `AccessGrantService`, `ConfigService`, `SecretService`,
`UserService`, `ApiKeyService`, `RoleService`, `RoleBindingService`, `JoinTokenService`,
`SegmentService`, `PathService`, `EventService`, `FlowService`, `AuditService`, `KindService`, and
`ObjectService` for the objects of all custom kinds ([operators.md](operators.md)).

Each kind has `List<Kinds>`, `Get<Kind>`, `Watch<Kinds>`, `Create<Kind>`, `Update<Kind>` and
`Delete<Kind>` where they make sense, plus its own methods (for example `RollbackDeployment`,
`WhoAmI`, `RenewApiKey`). The `.proto` files list them all.

An `AccessGrant` needs a scope of its own, `access_grants:write`, in the Private namespace it is in:
`network:write` does not include it. `from_namespace` must be a Default namespace. Its Services may be
created later.

Containers open ports to the public with `public_ports` in their spec: `port`, and either `target_port`
or `end_port` for a range. `public_ports` of the `Namespace` lists what they may open; to set it needs
the scope `public_ports:write`, which `namespaces:write` does not include. Other ports fail with
`PERMISSION_DENIED`, reserved ones with `INVALID_ARGUMENT`. `status.public_addresses` of containers,
Deployments and DaemonSets says where they are reached
([networking.md](networking.md#public-ports)).

- Objects carry `meta`: `name` (unique per namespace and kind, a DNS label), `namespace`, `labels`,
  `annotations` (free-form, never interpreted), a server-set prefixed `id`, and
  `resource_version`. An `Update` with a stale `resource_version` fails with `ABORTED`.
- `Create` requests take an optional `request_id`: a retry with the same ID returns the first
  result instead of creating a duplicate.
- `List` and `Watch` take `namespace` (empty: every namespace the caller may read) and
  `label_selector` (`k=v,k2=v2`).
- `Update` keeps the last 10 versions of the data of a Config or Secret in `history`;
  `RollbackConfig` and `RollbackSecret` return to one. Older values of Secrets are not in answers.
- `meta.owner` (`<kind>/<name>` of a custom object) is set at creation; the object is deleted with its
  owner.
- A `Watch` is a server stream: one `ADDED` event per existing object, one `SYNCED`, then `ADDED`,
  `MODIFIED` and `DELETED` as things change; it ends when the credential of the caller expires. Watches work over all three protocols.
- An `Ingress` with one route sets `path` or `port` with `service` and `service_port`; one with several
  sets `rules` instead, and `hosts` instead of `host`. Options that contradict each other fail with
  `INVALID_ARGUMENT` and a message that names them. To run your own ingress controller, give Ingresses a
  `class` and watch them; the built-in ingress ignores them.

## Authentication and authorization

Every call sends `Authorization: Bearer <token>`: the Hub admin token or an API key of a user or an
automation (`atellar api-keys create`). Keys are stored only as hashes and expire after 30 days;
`RenewApiKey` issues a new key for the calling one. The CLI renews the key of a saved context
after 10 days of use. Containers of a workload with a role get a credential of their own, see
[operators.md](operators.md#identity-of-containers).
What a key may do comes from its role bindings, see
[operations.md](operations.md#users-and-access). Unauthenticated calls fail with
`UNAUTHENTICATED`, forbidden ones with `PERMISSION_DENIED`.

The Hub's certificate is issued by the Atellar CA for the name `atellar` (plus the Hub's `--san`
values). A client trusts that CA only; `atellar login` stores its PEM in the CLI config file
(`ca_pem` of the context).

```bash
curl --cacert ca.pem --resolve atellar:7440:10.0.0.10 \
  -H "Authorization: Bearer $ATELLAR_KEY" -H 'Content-Type: application/json' \
  https://atellar:7440/atellar.v1.NamespaceService/ListNamespaces -d '{}'
```

## Rust client

[`crates/client`](../crates/client) wraps the generated clients of every service with the pinned CA
and an API key:

```rust
let hub = atellar_client::Client::new("10.0.0.10:7440", &api_key, &ca_pem)?;
let namespaces = hub.namespaces.list_namespaces(v1::ListRequest::default()).await?;
```

Programs that keep custom objects running use [`crates/operator`](operators.md#operators-in-rust).
