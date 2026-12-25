# Architecture

Atellar runs containers on Linux nodes in many clusters, managed from one place. This page
summarizes what is built; [plan.md](../plan.md) has the full design and its reasons (a few parts of
it are not built yet, see the end of this page).

## Components

Every role is the same `atellar` binary.

| Component | Command | Runs on | Does |
|-----------|---------|---------|------|
| Hub | `atellar hub run` | its own host, PostgreSQL | Public API, namespaces, IP blocks, identity, the CA, picks the cluster of each workload, coordinates clusters |
| Manager | `atellar manager run` | its own host, one per cluster | Scheduling, node health, workload controllers, path planning, route and endpoint sync |
| Agent | `atellar agent run` | every node | Runs containers through containerd, the eBPF datapath, WireGuard, probes, logs, flows |
| DNS | `atellar dns run` | system DaemonSet on every node | Namespace-aware resolver |
| Ingress | `atellar ingress run` | system DaemonSet on nodes labeled `atellar.io/ingress=true` | HTTPS and TCP entry point with ACME certificates |
| CLI | `atellar <noun> <verb>` | operator machine | Talks only to the Hub |

```
  CLI / integrations
         |  gRPC, Connect, gRPC-Web (TCP 7440)
       Hub ---- PostgreSQL
         |  one stream per Manager (Manager dials the Hub)
   +-----+---------------+
 Manager c1           Manager c2        (TCP 7441, PostgreSQL or memory)
   |   one stream per agent and per system workload (they dial the Manager)
 agents  ...          agents
   \__________ WireGuard backbone / underlay between all nodes __________/
```

- A cluster is only a name for the nodes connected to the same Manager. Every node is a worker;
  the Hub and Managers never run on nodes.
- Nodes talk only to their Manager, Managers only to the Hub. A Manager keeps running its cluster
  while the Hub is down; containers and traffic keep running while the Manager is down.
- The Hub decides which cluster a workload runs in (cluster labels, then most free CPU); the
  Manager decides which node.

## API and state

- One protobuf schema (`api/atellar/v1`), served by the Hub as gRPC, Connect and gRPC-Web on one
  port. See [api.md](api.md).
- The Hub stores everything in PostgreSQL. Migrations are embedded in the binary and applied at
  start. Several Hubs may share the database, all active behind a load balancer (see
  [operations.md](operations.md#hub)).
- A Manager stores its cluster state in PostgreSQL or in memory. With memory it must be the only
  replica and rebuilds its state from agent reports after a restart. With PostgreSQL several
  replicas elect a leader through a lease; agents list every replica (`--manager`, repeatable) and
  follow the leader.
- Agents are the source of truth for what runs on their node and re-report it on reconnect.

## Security

- The Hub owns one CA (its key is encrypted with the Hub's secret key). Every link is TLS with that
  CA, pinned by hash (`sha256:...`) on first contact: `atellar login`, `manager join`,
  `agent join`.
- Every caller sends a bearer credential: the Hub admin token, a user or automation API key, or
  the keys and tokens issued to Managers and nodes at join and to system workloads by their
  Manager. Keys and tokens last 30 days; Managers, agents and the CLI renew theirs automatically.
- Users and automations get permissions through roles and role bindings, optionally limited to one
  namespace. Every write is recorded in the audit log (`atellar audit`).
- Secrets are encrypted at rest in the Hub (AES-256-GCM) and kept on tmpfs on nodes.
- Containers get the default capabilities without `CAP_NET_RAW`, `no-new-privileges` and the
  default seccomp profile. Host networking, privileged mode and host path mounts are only allowed
  in the `atellar-system` namespace.

## Workloads

Containers, Deployments (rolling updates, `rollback`), DaemonSets, Jobs and CronJobs; startup,
liveness and readiness probes (`exec`, `http`, `tcp`); CPU, memory and pids limits through cgroup v2;
an optional per-container egress bandwidth limit. Configs and Secrets can be mounted as files or
passed as environment variables. A namespace's runtime class is `runc` (default) or `gvisor`; gVisor
needs the files of a [gVisor release](https://gvisor.dev/docs/user_guide/install/) (`runsc`,
`containerd-shim-runsc-v1` and `gvisor-bin`) in one directory of the agent's `PATH` on the node.

Node failure: a node that is silent for 3 seconds is `NotReady` and gets no traffic. When neither the
Manager nor its peers hear it for 60 seconds it is `Lost`, and its containers are recreated elsewhere
unless they belong to a DaemonSet or use `--failure-policy stay`. The node itself stops those
containers after 40 seconds, so a replica never runs twice. A Manager outage alone stops nothing. What
happens at every failure, and how fast, is in [operations.md](operations.md#failures).

## Networking

Namespaces, the WireGuard backbone with automatic path discovery, the eBPF datapath with one VRF
per routing domain, Services, DNS, Ingress, NetworkPolicy and AccessGrant are described in
[networking.md](networking.md).

## Not built yet

These parts of plan.md do not exist in the code yet: the WebUI, Prometheus metrics of roles
other than the ingress, user namespaces for containers and WireGuard key rotation. Persistent volumes are out of scope for
now.
