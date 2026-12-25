# Operations

How the Hub, Managers and agents are configured and run. The install flow is in
[getting-started.md](getting-started.md).

## Services and files

`<role> install` writes the flags set on its command line or in the environment to an env file,
installs a service (systemd unit in `/etc/systemd/system`, or an OpenRC script in `/etc/init.d`)
that runs `atellar <role> run`, and starts it. Run `install` again to change flags. Every flag of
`<role> run` can also be set as the environment variable shown in its `--help`
(`--database-url` is `ATELLAR_DATABASE_URL`).

| Role | Service | Env file | Credentials | Starts after |
|------|---------|----------|-------------|--------------|
| Hub | `atellar-hub` | `/etc/atellar/hub.env` | in PostgreSQL | `postgresql` if the database is on this host |
| Manager | `atellar-manager` | `/etc/atellar/manager.env` | `/etc/atellar/manager.json` from `manager join` | `postgresql` if the database is on this host |
| Agent | `atellar-agent` | `/etc/atellar/agent.env` | `/etc/atellar/agent.json` from `agent join` | `containerd` |

All of these files are mode 0600. Service logs go to the journal (systemd) or to
`/var/log/atellar/<service>.log` (OpenRC).

## Hub

| Flag | Default | |
|------|---------|---|
| `--database-url` | required | PostgreSQL URL; migrations are applied at start |
| `--admin-token` | required | Bootstrap and break-glass credential, full access |
| `--secret-key` | required | Base64 32-byte keys, comma-separated; the first encrypts, the others only decrypt |
| `--listen` | `:7440` | API and Manager address |
| `--advertise` | | `host:port` other Hubs reach this one on; required when several Hubs share the database |
| `--san` | | Extra names or IPs in the Hub's certificate, comma-separated |
| `--default-pool-v4`, `--default-pool-v6`, `--service-pool-v4`, `--service-pool-v6`, `--backbone-pool` | see [networking.md](networking.md#namespaces) | Address pools |
| `--system-image` | `ghcr.io/hasirciogluhq/atellar:<hub version>` | Image of the `dns` and `ingress` DaemonSets |
| `--acme-directory`, `--acme-email`, `--acme-ca` | Let's Encrypt | ACME server for ingress certificates; `--acme-ca` is a PEM file for a server that is not publicly trusted |

- The Hub's certificate always carries the name `atellar`, which clients verify; `--san` only
  matters for other clients such as `curl`.
- To rotate the secret key, put the new key first and keep the old one after it; on start every
  value under an old key is re-encrypted, after which the old key can be dropped.
- Several Hubs can share one database behind a load balancer, all serving the API. Give each its
  own `--advertise` and the same `--admin-token` and `--secret-key`. A Manager streams to one of
  them; the others send it Manager messages and container logs through that Hub, and flow
  watches gather the flows of every Hub.
- On start the Hub creates the CA (once) and the `atellar-system` namespace if missing, and brings
  the built-in roles and the `dns` and `ingress` DaemonSets back to their built-in form.

## Managers

| Flag | Default | |
|------|---------|---|
| `--advertise` | required | `host:port` nodes reach this replica on |
| `--listen` | `:7441` | Listen address |
| `--database-url` | empty: memory | PostgreSQL URL |
| `--credentials` | `/etc/atellar/manager.json` | From `manager join` |

- With the memory store a Manager must be the only replica of its cluster; after a restart it
  rebuilds the cluster from agent reports.
- With PostgreSQL run several replicas: `manager join` once, copy `manager.json` to every replica,
  give each its own `--advertise`, and list every replica on the nodes
  (`agent join --manager a:7441 --manager b:7441`). One replica leads; the others send agents to
  the leader.
- The Manager renews its own credentials and rewrites `manager.json`.

## Agents

| Flag | Default | |
|------|---------|---|
| `--containerd` | `/run/containerd/containerd.sock` | containerd socket |
| `--dns-domain` | `atellar.internal` | Cluster DNS domain, containers' search path |
| `--credentials` | `/etc/atellar/agent.json` | From `agent join`; the agent rewrites it when it renews its certificate and token |

`agent join` flags: `--manager` (repeatable), `--token`, `--ca-cert-hash`, `--name` (default: the
hostname), `--label` (repeatable).

What the agent keeps on the node:

| Path | Contents |
|------|----------|
| containerd namespace `atellar` | the node's containers and images |
| `/var/log/atellar/containers/<namespace>/<name>.log` | container output, Docker json-file lines, rotated at 10 MB, 5 files |
| `/var/lib/atellar` | specs of the node's containers and its relay sessions, for agent restarts |
| `/run/atellar` | Config and Secret files, `resolv.conf` of containers (tmpfs) |
| `/run/netns/<namespace>_<name>` | container network namespaces |
| `/sys/fs/bpf/atellar` | pinned eBPF programs and maps |

Containers and their networking keep running when the agent stops, restarts or is upgraded; the new
agent adopts them. Log shippers can read `/var/log/atellar/containers` through a DaemonSet in
`atellar-system` with `--mount-host`.

## Nodes

| Command | |
|---------|---|
| `atellar nodes list` | cluster, state, backbone and public IP, addresses, agent version |
| `atellar nodes label NODE k=v k2-` | set or remove labels (`atellar.io/ingress`, `atellar.io/relay`, `atellar.io/public`, your own for `--node-selector`) |
| `atellar nodes cordon NODE` / `uncordon NODE` | stop or resume placing new containers on it |
| `atellar nodes delete NODE` | remove it and revoke its credentials |

Node states and how containers move off lost nodes are described in
[architecture.md](architecture.md#workloads).

## Users and access

```bash
atellar users create alice --display-name "Alice A."
atellar role-bindings create alice-deploy --user alice --role deployer --scope-namespace shop
atellar api-keys create --user alice                  # shown once
atellar api-keys create --automation billing          # for an integration
atellar roles create ns-admin --scope namespaces:write --scope workloads:write
```

Built-in roles: `admin` (everything), `viewer` (read everything except Secrets and API keys),
`deployer` (read, plus write workloads, network objects, Configs, Secrets and custom objects). A scope is `admin`,
`read`, `<kind>:read` or `<kind>:write` (kinds as table names: `namespaces`, `daemon_sets`,
`network_policies`, ...), `workloads:read|write`, `network:read|write`, or for custom objects
`objects:read|write` and `objects/<kind>:read|write`. `access_grants:write`, which opens a Private
namespace, and `public_ports:write`, which decides the ports a namespace may open to the public, are in
no group and only `admin` has them. A binding without
`--scope-namespace` covers every namespace. `atellar whoami` shows the current identity and
`atellar audit` the recent writes.
