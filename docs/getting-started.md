# Getting started

This sets up one Hub, one cluster with its Manager, a few nodes, and runs a first workload.

## Requirements

| Machine | Needs |
|---------|-------|
| every machine | Linux amd64 or arm64, root |
| Hub | PostgreSQL reachable from it (CI tests against PostgreSQL 17) |
| Manager | its own host, not a node; PostgreSQL only for several replicas |
| node | containerd 1.7 or newer running (images are pulled with its Transfer service), cgroup v2, bpffs mounted at `/sys/fs/bpf`, a kernel with WireGuard and VRF (5.10 or newer) |

Nodes need no network setup: they find their paths to each other (private networks, public IPs,
NAT) on their own. The ports to open are listed in [networking.md](networking.md#ports).

The DNS and ingress system DaemonSets run the image given by the Hub's `--system-image` (default
`ghcr.io/hasirciogluhq/atellar:<hub version>`, published with every release); every node must be able to pull it. To use your own, build
it from the repository's `Dockerfile` and push it to a registry your nodes reach.

## 1. Install the binary

On every machine (Hub, Managers, nodes and the operator machine):

```bash
curl -fsSL https://github.com/hasirciogluhq/atellar/releases/latest/download/install.sh | sudo bash
```

This installs `/usr/local/bin/atellar` and starts nothing.

On the operator machine, Homebrew works too: `brew install hasirciogluhq/tap/atellar`. The other machines
need `install.sh`, because the services run `/usr/local/bin/atellar`.

## 2. Hub

```bash
sudo atellar hub install \
  --database-url "postgres://atellar:secret@localhost:5432/atellar" \
  --admin-token "$(openssl rand -hex 32)" \
  --secret-key "$(openssl rand -base64 32)"
```

This writes `/etc/atellar/hub.env` (mode 0600) and starts the `atellar-hub` service (systemd or
OpenRC), listening on TCP 7440. Keep the admin token and the secret key: the secret key encrypts
Secrets and the CA key, and losing it loses them. The Hub logs its CA hash at start
(`hub serving ... ca=sha256:...`); read it with `journalctl -u atellar-hub` (systemd) or from
`/var/log/atellar/atellar-hub.log` (OpenRC).

## 3. Operator machine

```bash
atellar login --hub 10.0.0.10:7440 --token <ADMIN_TOKEN> --ca-cert-hash <CA_HASH>
atellar clusters create prod --label region=eu
atellar join-tokens create --kind manager --cluster prod
atellar join-tokens create --cluster prod
```

Each `join-tokens create` prints the matching join command with the token and the CA hash. Tokens
are valid for 24 hours and have unlimited uses unless `--ttl` or `--max-uses` say otherwise.

## 4. Manager

On the cluster's Manager host:

```bash
sudo atellar manager join --hub 10.0.0.10:7440 --token <MANAGER_TOKEN> --ca-cert-hash <CA_HASH>
sudo atellar manager install --advertise 10.0.0.11:7441
```

`--advertise` is the address nodes reach this Manager on. Without `--database-url` the Manager keeps
its state in memory. For more replicas see [operations.md](operations.md#managers).

## 5. Nodes

On every node, with containerd 1.7 or newer running (`containerd --version`):

```bash
sudo atellar agent join --manager 10.0.0.11:7441 --token <NODE_TOKEN> --ca-cert-hash <CA_HASH>
sudo atellar agent install
```

Add `--label atellar.io/ingress=true` to `agent join` on nodes that should serve public traffic,
and `--label atellar.io/relay=true` on public nodes that may relay for nodes behind NAT. Labels can
also be changed later with `atellar nodes label`.

```bash
atellar nodes list
atellar paths list
```

## 6. Run something

Everything lives in a namespace; create one first.

```bash
atellar namespaces create demo
atellar deployments create web -n demo --image docker.io/library/nginx:1.27 \
  --replicas 2 --label app=web --cpu 250m --memory 128Mi --readiness-probe http:80/
atellar services create web -n demo --selector app=web --port 80
atellar containers list -n demo
atellar containers logs <CONTAINER> -n demo -f
```

Other containers in `demo` now reach the Service as `web`. To publish it, point a DNS name at an
ingress node and add an Ingress; the certificate comes from Let's Encrypt:

```bash
atellar ingresses create web -n demo --host www.example.com --service web --service-port 80
```

## Removing Atellar

```bash
atellar nodes delete <NODE>        # on the operator machine, for a node
curl -fsSL https://github.com/hasirciogluhq/atellar/releases/latest/download/uninstall.sh | sudo bash -s -- --yes
```

`uninstall.sh` stops and removes the `atellar-hub`, `atellar-manager` and `atellar-agent` services,
the node's containers and images, its network state (links, routes, rules, the nftables table,
pinned eBPF objects), `/etc/atellar`, `/var/lib/atellar`, `/var/log/atellar` and the binary. It
does not touch the Hub's database.
