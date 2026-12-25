# Atellar

Atellar runs containers on Linux machines across many clusters and locations, managed from one
place. A Hub holds the API and the global state, one Manager per cluster schedules and heals, and an
agent on every node runs the containers through containerd and builds the network itself: eBPF and
VRFs on the node, a WireGuard backbone between nodes that finds its own paths through private
networks, public IPs and NAT. One `atellar` binary covers every role and the CLI.

## What it does

- **Many clusters, one API**: namespaces, Services and Ingresses are global; the Hub places each
  workload on a cluster by labels, the cluster's Manager on a node.
- **Workloads**: containers, Deployments with rolling updates and rollback, DaemonSets, Jobs and
  CronJobs; startup, liveness and readiness probes; CPU, memory, pids and egress bandwidth limits;
  Configs and Secrets as files or environment variables.
- **Namespaces**: Default namespaces share one address space and talk to each other, limited by
  NetworkPolicy; Private namespaces bring their own (overlapping) CIDRs and are isolated, except
  for the Services an AccessGrant opens. Every container is dual stack.
- **Zero-config node networking**: nodes discover each other and pick the best path per pair:
  plain underlay in trusted segments, WireGuard over a private network, direct WireGuard, hole
  punched through NAT, or relayed through a labeled node that only sees ciphertext.
- **Services and DNS**: a stable virtual IP balanced by eBPF socket hooks, or DNS-only Services; a
  namespace-aware DNS server on every node.
- **Ingress**: HTTPS by host and path with automatic ACME (Let's Encrypt) certificates, and TCP
  ports with optional PROXY protocol, served from any ingress node in any cluster.
- **Resilience**: a Manager restarts without losing its cluster, even on the memory store; traffic
  and containers keep running while the Manager or Hub is down; a silent node gets no traffic
  after 3 seconds and its containers move after 60; a failed rollout returns by itself.
- **Security**: TLS everywhere with a pinned CA, 30-day keys that Managers, nodes and the CLI renew on
  their own, roles and role bindings per namespace, an audit log, Secrets encrypted at rest.
- **Integrations**: gRPC, Connect (JSON over HTTP) and gRPC-Web on one port, server-streaming
  watches, idempotent creates, a Rust client and an SDK for operators.

## Quick start

```bash
# Every machine
curl -fsSL https://github.com/hasirciogluhq/atellar/releases/latest/download/install.sh | sudo bash

# Hub (needs PostgreSQL; logs the CA hash). Keep the secret key, 32 random
# bytes in base64 (openssl rand -base64 32): it encrypts Secrets and the CA key.
sudo atellar hub install --database-url "postgres://atellar:secret@localhost:5432/atellar" \
  --admin-token <ADMIN_TOKEN> --secret-key <SECRET_KEY>

# Operator machine
atellar login --hub 10.0.0.10:7440 --token <ADMIN_TOKEN> --ca-cert-hash <CA_HASH>
atellar clusters create prod
atellar join-tokens create --kind manager --cluster prod
atellar join-tokens create --cluster prod

# Manager of the cluster (its own host)
sudo atellar manager join --hub 10.0.0.10:7440 --token <MANAGER_TOKEN> --ca-cert-hash <CA_HASH>
sudo atellar manager install --advertise 10.0.0.11:7441

# Every node (containerd 1.7 or newer must be running)
sudo atellar agent join --manager 10.0.0.11:7441 --token <NODE_TOKEN> --ca-cert-hash <CA_HASH>
sudo atellar agent install

# Run something
atellar namespaces create demo
atellar deployments create web -n demo --image docker.io/library/nginx:1.27 --replicas 2 --label app=web
atellar services create web -n demo --selector app=web --port 80
atellar containers list -n demo

# Remove Atellar from a machine
curl -fsSL https://github.com/hasirciogluhq/atellar/releases/latest/download/uninstall.sh | sudo bash -s -- --yes
```

The full walkthrough is in [docs/getting-started.md](docs/getting-started.md).

## Documentation

- [Getting started](docs/getting-started.md)
- [Architecture](docs/architecture.md)
- [Networking](docs/networking.md)
- [Operations](docs/operations.md)
- [CLI](docs/cli.md)
- [API](docs/api.md)
- [Development](docs/development.md)

## Status

Atellar is early software. Not built yet: the WebUI, Prometheus metrics of roles
other than the ingress, user namespaces for containers and WireGuard key rotation. There are no persistent volumes.

## License

Free for individuals, non-profits, and organizations with annual gross revenue
below **USD 1,000,000**. Organizations at or above that threshold need a
commercial license for production use. This is a source-available license,
not an OSI-approved open source license. See [LICENSE](LICENSE) for the
binding terms.
