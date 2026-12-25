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
| `/var/log/atellar/containers/<namespace>/<name>.log` | container output, Docker json-file lines, rotated at 10 MB, 5 files; removed an hour after the last line of a deleted container |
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

## Failures

Nothing below needs an operator, except where it says so.

| What happens | What Atellar does | How fast |
|---|---|---|
| A container ends or its liveness probe fails | Starts it again, as `--restart` says; a second crash in a row waits 1s, then twice as long each time, up to 5 minutes. 10 minutes without a crash forget the earlier ones | at once |
| A container is out of memory | Ends all of its processes and starts it again like after a crash (gVisor decides by itself) | at once |
| A Config, Secret or image is missing | The container waits; its status says for what | starts as soon as it arrives; pulls that fail are tried again every 5s |
| A node is silent | `NotReady`: its containers leave Services, DNS and ingress. If its peers still reach it, they stay | 3s; 15s when most nodes are silent or the Manager just started |
| A node is gone | `Lost`: its containers are created on other nodes | 60s, set per cluster |
| A node is cut off but runs | It stops those containers itself before others run; they start again, or go if they were replaced, when it is back | 40s (two thirds of the time above, at least 20s earlier) |
| A Manager stops | Containers, traffic, DNS and ingress go on; nothing new is scheduled. With PostgreSQL another replica takes over | 15s |
| The Hub stops | Clusters go on by themselves; the API is away. Managers connect again when it is back | within 5s of its return |
| PostgreSQL stops | Writes fail, all that runs goes on. The leading Manager steps down after 12s and its service starts it again until the database is back | within seconds of its return |
| containerd stops | Containers go on. The agent starts and stops containers again when it is back, and notices those that ended meanwhile | within 5s of its return |
| The agent stops | Containers and their network go on, without probes. Longer than the time after which a node is gone, the node counts as gone | its service starts it again |
| Somebody deletes the nftables table, a veth, a route, a rule, a filter or a WireGuard peer | The agent sets the node's network right. If something keeps changing it, the pause between two repairs grows from 1 to 30 seconds | within a second; other changes (sysctls, neighbor entries) every 30s |
| The disk for logs is full | New log lines are dropped; containers go on and start | |
| Deleted containers left logs and images | Logs go an hour after the last line. When a disk is 90% full, logs of deleted containers go at once, and so do unused images older than an hour | looked at every 10 minutes |
| A rollout fails | It stops, the old containers go on, and the Deployment returns to the last revision that worked | see [Rollouts](#rollouts) |

- Set the time after which containers of a silent node move with `atellar clusters create NAME
  --node-lost-after SECONDS` or `atellar clusters set-node-lost-after NAME SECONDS` (at least 40, default 60).
  Nodes always stop theirs earlier, whatever it is.
- When more than half of a cluster's nodes are gone at once, its Manager cannot know whether they are
  dead or it is cut off itself, so nothing is replaced. If they are dead, confirm it with
  `atellar nodes delete NODE`. In a cluster of two nodes, one of them can be lost.
- Do not stop the agent of a node for longer than that time while its containers run, and do not pause
  VMs of nodes: a node that is not running cannot stop its containers, and they run elsewhere, too.
- After a power failure of a whole cluster, containers start when the Manager has the state of the Hub.
- `--failure-policy stay` keeps a container on its node: it is neither moved nor stopped.

### Rollouts

A new container of a Deployment counts when it is ready and stays so for 5 seconds (at once with a
readiness probe, 30 seconds after a restart). A rollout fails when a new container crashed three times
or is not ready within `--progress-deadline` seconds (default 300). It then stops with the old containers
in place, and the Deployment returns to its last revision that worked: `atellar deployments list` shows it
in the column ROLLOUT, `atellar events list -n NAMESPACE` has `RolledBack` or `RolloutFailed` with the reason.

It stays with the failed revision, and the old containers, when

- `--disable-auto-rollback` is set or no revision worked yet;
- that revision worked before: then a Secret or Config that it uses broke it, which no rollback repairs;
- the same template failed before and was set again: you meant it.

`atellar deployments rollback` returns by hand, without `--revision` to the last revision that worked.

## Upgrades

Run `install.sh` (see [getting-started.md](getting-started.md#1-install-the-binary)) on every machine; it
replaces the binary and restarts nothing. Then restart the services in this order:

1. every Hub: `systemctl restart atellar-hub`. It brings its database up to date, and the `dns` and
   `ingress` DaemonSets roll to its version;
2. the Managers of a cluster: `atellar-manager`;
3. its nodes, one after the other: `atellar-agent`. Wait until `atellar nodes list` shows the node `ready`
   with the new version.

Containers go on and keep their addresses. While the `dns` container of a node is replaced, a name
lookup there can take the resolver's timeout for both nameservers longer (10 seconds by default). Back up the Hub's database first: going
back to an older version means going back to that backup.

This is also the way from the versions before 2.0.0, which were written in Go: flags, credentials,
databases and the containers on the nodes stay as they are. CI upgrades the last of them under traffic.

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
