# CLI

`atellar` is the only CLI. It talks to the Hub; the role commands (`hub`, `manager`, `agent`, `dns`,
`ingress`) run and install the components and are covered in [operations.md](operations.md).
`atellar <command> --help` is the full reference; this page is the map.

## Global flags

| Flag | |
|------|---|
| `--context NAME` | saved Hub to use for this call (env `ATELLAR_CONTEXT`) |
| `-o, --output table\|json` | output format (default `table`) |

## Contexts

```bash
atellar login --hub 10.0.0.10:7440 --token <API_KEY_OR_ADMIN_TOKEN> --ca-cert-hash sha256:... [--name prod]
atellar contexts list
atellar contexts use prod
atellar contexts delete prod
atellar whoami
```

`login` fetches the Hub's CA, refuses it unless it matches the hash, checks the token and saves the
context (default name: the Hub address). Contexts live in `atellar/config.json` in the user's
configuration directory (`~/.config` on Linux), mode 0600, or in `$ATELLAR_CONFIG`.

## Nouns and verbs

Every noun has `list`, `get NAME`, `watch` and `delete NAME...` unless noted. Namespaced nouns take
`-n NAMESPACE`; `list` and `watch` take `-l k=v,k2=v2` (label selector). `get` prints JSON.

| Noun | Namespaced | Own verbs |
|------|------------|-----------|
| `namespaces` | | `create` (`--type default\|private`, `--cidr`, `--service-cidr`, `--egress`, `--runtime-class runc\|gvisor`, `--public-port`), `allow-ports NAME [PORT...]` ([public ports](networking.md#public-ports) its containers may open; administrators only); deleting one deletes everything in it |
| `clusters` | | `create`, `label`, `set-node-lost-after` |
| `nodes` | | `label`, `cordon`, `uncordon` |
| `join-tokens` | | `create` (`--kind node\|manager`, `--cluster`, `--ttl`, `--max-uses`) |
| `containers` | yes | `create`, `logs [-f] [--tail N]` |
| `deployments` | yes | `create`, `scale NAME N`, `set-image NAME IMAGE`, `rollback NAME [--revision N]` |
| `daemonsets` | yes | `create` |
| `jobs` | yes | `create` |
| `cronjobs` | yes | `create`, `suspend`, `resume` |
| `services` | yes | `create` |
| `ingresses` | yes | `create` |
| `network-policies` | yes | `create` |
| `access-grants` | yes | `create` (`--from NAMESPACE`, `--from-selector k=v`, `--service NAME[:PORT]`), see [networking.md](networking.md#accessgrant) |
| `configs`, `secrets` | yes | `set`, `unset`, `history`, `rollback`, see [below](#configs-and-secrets) |
| `kinds` | | `create`, `update` (`--field NAME=TYPE[:DEFAULT]`, `--template FILE`), see [operators.md](operators.md) |
| `users` | | `create` |
| `api-keys` | | `create` (`--user` or `--automation`) |
| `roles` | | `create` (`--scope`) |
| `role-bindings` | | `create` (`--user` or `--automation`, `--role`, `--scope-namespace`) |
| `segments` | | `trust NAME true\|false`; no `delete` |
| `paths` | | `override NAME`; no `delete` |
| `events` | yes | only `list` and `watch` |

Commands without a noun: `flows`, `audit`, `whoami`, `login`, `contexts`, `version`, and for the
objects of your own kinds `create|list|get|update|delete|watch KIND`, see [operators.md](operators.md).

## Configs and Secrets

```bash
atellar configs set app -n shop LOG=debug REGION=eu     # creates it, or changes these keys only
atellar secrets set db -n shop --from-env-file .env     # KEY=VALUE lines
atellar secrets set tls -n shop --from-file tls.key --from-file cert=server.crt
atellar configs unset app -n shop REGION
atellar configs history app -n shop
atellar configs rollback app -n shop                    # or --to VERSION
atellar secrets get db -n shop --show-values
```

- Values of Secrets are printed as `<hidden>` everywhere except by `get --show-values`. Values that
  are no text are printed in base64 after `base64:`. Prefer the file flags for passwords: arguments
  stay in the history of your shell.
- In an env file, empty lines and lines that start with `#` are skipped, `export` and quotes around a
  value are removed, and nothing is expanded. A key that is given twice has its last value;
  arguments win over `--from-file`, and that over `--from-env-file`.
- The last 10 versions are kept. A rollback makes the old data the newest version.
- `--env-from config/app` gives a workload every key as a variable, `--env-secret DB=db/password`
  a single one. When a value that a Deployment uses this way changes, its containers are replaced one
  after the other, like for a new image. Containers of other workloads see it when they are next created.
- Files of `--mount-config` and `--mount-secret` change in place in running containers, without a restart.

## Workload flags

`containers`, `deployments`, `daemonsets`, `jobs` and `cronjobs create` share these flags:

| Flag | |
|------|---|
| `--image` | required |
| `--command`, `--args` | entrypoint and arguments, comma-separated |
| `--env NAME=VALUE` | repeatable |
| `--env-config`, `--env-secret` | `NAME=OBJ/KEY`, or `NAME=OBJ` for every key, prefixed with `NAME` |
| `--env-from config/NAME\|secret/NAME` | every key as a variable |
| `--mount-config`, `--mount-secret` | `PATH=OBJ` (a directory) or `PATH=OBJ/KEY` (a file) |
| `--cpu`, `--memory` | requests for scheduling (`500m`, `2`; `256Mi`, `1Gi`) |
| `--cpu-limit`, `--memory-limit`, `--pids-limit`, `--bandwidth` | limits; bandwidth is egress in bits per second (`100M`) |
| `--startup-probe`, `--liveness-probe`, `--readiness-probe` | `http:PORT/PATH`, `tcp:PORT` or `exec:COMMAND` |
| `--restart` | `always`, `on-failure` or `no` |
| `--label k=v` | labels of the containers (Service and policy selectors match them) |
| `--cluster-selector k=v`, `--node-selector k=v` | where it may run |
| `--public-port PORT[:TARGET][/udp]` or `FIRST-LAST[/udp]` | ports at the public addresses of the node, repeatable, see [networking.md](networking.md#public-ports) |
| `--role ROLE` | the containers may use the Hub API with this role in their namespace, see [operators.md](operators.md#identity-of-containers) |
| `--host-network`, `--privileged`, `--mount-host PATH=HOSTPATH[:ro]` | `atellar-system` only |

Kind-specific: `containers --failure-policy reschedule|stay`; `deployments --replicas`,
`--max-surge`, `--max-unavailable`, `--progress-deadline SECONDS`, `--disable-auto-rollback`
(see [operations.md](operations.md#rollouts)); `jobs` and `cronjobs --completions`, `--parallelism`,
`--backoff-limit`; `cronjobs --schedule "*/5 * * * *"`, `--concurrency allow|forbid|replace`.

## Ingress flags

`ingresses create` publishes Services; [networking.md](networking.md#ingress) explains the options.

| Flag | |
|------|---|
| `--protocol http\|tcp` | default `http` |
| `--host HOST` | HTTP host name, or `*.DOMAIN` with `--tls-secret` or `--tls-passthrough`; repeatable |
| `--path PATH[=SERVICE:PORT[,timeout=SECONDS]]` | HTTP path prefix (default `/`); repeatable |
| `--port PORT[=SERVICE:PORT[,timeout=SECONDS]]` | public TCP port; repeatable |
| `--service`, `--service-port` | the Service of paths and ports that name none |
| `--timeout`, `--proxy-protocol` | idle timeout in seconds; PROXY protocol v2 header (TCP) |
| `--tls-secret`, `--tls-passthrough`, `--no-https-redirect` | certificate and TLS |
| `--strip-prefix`, `--request-header NAME=VALUE`, `--remove-request-header NAME`, `--response-header NAME=VALUE`, `--remove-response-header NAME` | changes to requests and responses; the header flags are repeatable |
| `--backend-protocol http1\|h2c\|https`, `--backend-ca CONFIG`, `--backend-skip-verify` | connection to the Service |
| `--allow-cidr CIDR`, `--rate-limit N/s\|m\|h`, `--max-body 10Mi` | limits |
| `--sticky`, `--access-log`, `--class NAME` | |

## Examples

```bash
atellar secrets set db -n shop password=s3cret
atellar deployments create api -n shop --image ghcr.io/acme/api:1.4 --replicas 3 --label app=api \
  --env-secret DB_PASSWORD=db/password --readiness-probe http:8000/healthz --cluster-selector region=eu
atellar deployments set-image api -n shop ghcr.io/acme/api:1.5
atellar deployments rollback api -n shop
atellar deployments create my-proxy -n platform --image ghcr.io/acme/proxy:1 --public-port 80/tcp \
  --public-port 443/udp --public-port 20000-20999/tcp
atellar ingresses create web -n shop --host a.com --path /api=api:8080 --path /=web:80 --tls-secret cert
atellar cronjobs create report -n shop --image ghcr.io/acme/report:1 --schedule "0 3 * * *"
atellar containers logs <CONTAINER> -n shop -f
atellar flows -n shop --watch
```
