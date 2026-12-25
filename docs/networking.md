# Networking

Atellar builds container networking itself: veth pairs, eBPF programs, one VRF per routing domain,
a WireGuard backbone between nodes, nftables for NAT and policy, its own DNS server and ingress
proxy. There is no Linux bridge, no VXLAN and no third-party overlay. Nodes need no network
configuration: paths between them are discovered. The design and the packet formats are in
[plan.md](../plan.md#networking); this page is the operator's view.

## Namespaces

A namespace is global: the same name is the same namespace in every cluster. Its network type is
fixed at creation.

| Type | Addresses | Reaches |
|------|-----------|---------|
| `default` | from the Hub's global pools, unique everywhere | its own and every other Default namespace (limit it with NetworkPolicy), the internet |
| `private` | from its own `--cidr` (one IPv4 and one IPv6 prefix), may overlap with any other namespace | only itself and the internet; an [AccessGrant](#accessgrant) lets Default namespaces in |

Every container gets one IPv4 and one IPv6 address. The internet is reachable unless the
namespace was created with `--egress=false`. Ingress traffic and [public ports](#public-ports) reach
both types.

```bash
atellar namespaces create shop
atellar namespaces create cust-a --type private \
  --cidr 10.200.0.0/16,fd00:200::/48 --service-cidr 10.201.0.0/16,fd00:201::/108
```

Address pools are Hub flags (defaults shown):

| Flag | Default | Used for |
|------|---------|----------|
| `--default-pool-v4`, `--default-pool-v6` | `10.128.0.0/9`, `fd00:a7e1:1::/48` | containers of Default namespaces |
| `--service-pool-v4`, `--service-pool-v6` | `10.96.0.0/12`, `fd00:a7e1:2::/108` | Service IPs of Default namespaces |
| `--backbone-pool` | `100.64.0.0/10` | one backbone IP per node |

The Hub hands each cluster address blocks; the Manager allocates container addresses from them and
keeps a freed address unused for 10 minutes.

## Backbone and paths

Every node gets a backbone IP on the `atl-bb` device and a WireGuard device `atl-wg` (UDP 51820).
Node-to-node traffic always uses backbone IPs as outer addresses, and WireGuard peers allow only
backbone IPs, so overlapping container addresses never confuse it.

Discovery is automatic. The agent reports its interface addresses; the Manager checks whether the
address a node connects from answers a UDP probe (port 7474) to tell public nodes from nodes behind
NAT; agents probe each other's private addresses to find **segments** (sets of nodes that reach
each other directly over a private network). Per node pair the Manager picks the first path that
works:

| Path | When |
|------|------|
| `underlay` | same segment, the segment is marked trusted, same cluster; no encryption |
| `wireguard-underlay` | same segment; WireGuard over the private addresses |
| `wireguard-direct` | at least one side has a public IP, or both are behind NAT and hole punching works |
| `wireguard-relay` | otherwise, through a relay node |

- Hole punching uses the NAT mappings that directly connected peers observe. A punch that is not up
  within 30 seconds relays for 10 minutes and is then tried again. Symmetric NATs need a relay.
- A relay is a node with a public IP and the label `atellar.io/relay=true`. It
  forwards WireGuard packets unchanged on a per-pair UDP port (51900-51999), so it never sees
  plain text. No node relays unless labeled.
- Segments are untrusted by default. Trust one only if you trust everything on that network:
  `atellar segments trust <segment> true`.
- Inspect and override: `atellar segments list`, `atellar paths list`,
  `atellar paths override <path> --pin wireguard-relay --relay <node>` (also `--forbid-relay`,
  `--disable`, `--clear`).

Pairs in different clusters follow the same rules, coordinated through the Hub; trusted underlay
is only used within one cluster, and a pair's relay belongs to the cluster that plans the pair. A node behind NAT needs at least one public node to
learn its NAT mapping, and a relay node in its cluster for peers it cannot hole punch.

## Datapath

- Each container has a veth pair: `eth0` inside (MTU 1329), `atl<suffix>` on the host. The gateway
  is `169.254.1.1` / `fe80::1`; neighbor entries are static.
- A routing domain is a VRF (`atl-vrf<N>`) with its own routing table: one shared by every Default
  namespace on the node, one per Private namespace. The kernel routes inside it; eBPF only
  encapsulates traffic for other nodes (UDP 7472 over the backbone) and decapsulates what
  arrives, and drops spoofed source addresses.
- Conntrack zones keep overlapping addresses apart; internet egress is masqueraded on the node.
- Programs and maps are pinned under `/sys/fs/bpf/atellar`, so an agent restart or upgrade keeps
  running containers connected. Programs attach with TCX on kernel 6.6 and newer, `clsact` before.

## Services

A Service gives the ready containers matching a selector in one namespace one name, across all
clusters.

```bash
atellar services create web -n shop --selector app=web --port 80:8000
```

- `--mode vip` (default) also allocates a Service IP pair. Connections are balanced by eBPF socket
  hooks when the application connects (no per-packet NAT); traffic that bypasses them (for example
  gVisor) falls back to nftables DNAT. Backends in the same cluster are preferred.
- `--mode dns`: no Service IP; the name resolves to the ready backends' addresses.
- `--port` is `[NAME:]PORT[:TARGET][/udp]`; readiness probes decide which containers are backends.

## DNS

The `dns` system DaemonSet answers on `169.254.1.53` and `fd00:a7e1::53` on every node.
Containers get it in `/etc/resolv.conf` with the cluster domain (`atellar.internal` by default,
agent flag `--dns-domain`) as search path.

- `<name>` resolves in the asking container's namespace, `<name>.<namespace>` in another Default
  namespace (from a Private namespace only its own). A name is a container (including Deployment
  replicas) or a Service. `<name>.<namespace>` of a Private namespace exists only for the containers
  that an [AccessGrant](#accessgrant) lets reach that Service; all others get `NXDOMAIN`.
- Other names go to the node's upstream resolvers.
- Records are pushed by the Manager; DNS keeps answering from the last records while the Manager is
  down.

## Ingress

The `ingress` system DaemonSet runs on nodes labeled `atellar.io/ingress=true` (set it with
`agent join --label` or `atellar nodes label`). Any node that clients can reach can be an ingress
node; labeling a running node takes effect within seconds, without a restart. For everything it does not
do, containers can have [public ports](#public-ports) of their own.

```bash
atellar ingresses create web -n shop --host shop.example.com --service web --service-port 80
atellar ingresses create db -n shop --protocol tcp --port 5432 --service db --service-port 5432 --proxy-protocol
atellar ingresses create site -n shop --host a.com --host '*.a.com' --tls-secret cert \
  --path /api=api:8080,timeout=300 --path /=web:80
```

- HTTP Ingresses serve HTTPS by host and path prefix and redirect HTTP to HTTPS. Point the host's
  DNS at your ingress nodes; certificates come from ACME (Let's Encrypt by default; HTTP-01 and
  TLS-ALPN-01), one order per host across all ingress nodes, stored as Secrets in `atellar-system`.
  `atellar ingresses get` shows when the certificate is ready.
- TCP Ingresses open public ports on every ingress node, optionally with a PROXY protocol v2
  header. UDP needs a [public port](#public-ports).
- One Ingress can have several hosts and several paths or ports, each with its own Service. The
  longest path prefix wins, and an exact host wins over a wildcard. Two Ingresses may share a host
  if their paths differ and its certificate comes from the same place.
- To route public traffic with your own proxy, [run your own ingress](#run-your-own-ingress).
- Ingresses are global: any ingress node in any cluster serves every Ingress. It reaches backends
  through an origin tunnel (HTTP/2 over mutual TLS) to the backend node's agent on
  `<backbone ip>:7473`, which connects to the container through its VRF.
- ACME settings are Hub flags (`--acme-directory`, `--acme-email`, `--acme-ca`) and reach the
  ingress DaemonSet automatically.

### Certificates

`--tls-secret NAME` takes the certificate from a Secret of the Ingress's namespace with the keys
`tls.crt` (the chain) and `tls.key`. Wildcard hosts (`*.a.com`, one label) need one. A changed Secret
is used for new connections within seconds; while it is broken or missing, running ingress nodes keep
the last good certificate, and the status of the Ingress says what is wrong. Only the ingress gets
these values.

`--tls-passthrough` forwards TLS connections unopened to one Service, chosen by server name (SNI). The
Service brings the certificate, and options that need to see requests are refused.

### Options

| Option | Works with | |
|--------|------------|---|
| `--no-https-redirect` | HTTP | serve plain HTTP too |
| `--strip-prefix` | HTTP | the Service does not see the matched path prefix; it gets it as `X-Forwarded-Prefix` |
| `--request-header`, `--response-header` `NAME=VALUE`, `--remove-request-header`, `--remove-response-header` | HTTP | change headers |
| `--backend-protocol h2c` | HTTP | HTTP/2 without TLS to the Service, for gRPC with streams and trailers |
| `--backend-protocol https` | HTTP | TLS to the Service, verified as `<service>.<namespace>` with `--backend-ca CONFIG` (key `ca.crt`), or unverified with `--backend-skip-verify` |
| `--rate-limit 100/s` | HTTP | per client address (IPv6: per /64) and ingress node; more gets 429 |
| `--max-body 10Mi` | HTTP | larger request bodies get 413 |
| `--sticky` | HTTP | a cookie keeps a client on its container while that is ready |
| `--access-log` | HTTP | one structured log line per request, without the query string |
| `--allow-cidr 192.0.2.0/24` | all | other clients get 403, or a closed connection for TCP and passthrough |
| `--timeout 30` | all | HTTP: seconds until the response starts. TCP and passthrough: seconds without data |
| `--class NAME` | all | see below |

The Service gets the client's address in `X-Forwarded-For`; what clients claim in this and similar
headers is dropped. Paths with `.` or `..` segments get 404, so that no route's options are bypassed.

Limits by client address use the address of the connection, so a proxy in front of the ingress
counts as one client.

### Classes

The built-in ingress serves Ingresses without a class or with class `atellar`. Any other class is left
to your own controller, which reads its Ingresses from the API; the Hub still validates them, but
orders no certificates, and hosts and ports only conflict within a class.

### Metrics

Every ingress node serves Prometheus metrics on `http://<backbone ip>:7475/metrics`, which is not a
public address: `atellar_ingress_requests_total` by status, the histogram
`atellar_ingress_request_duration_seconds` and `atellar_ingress_open_connections`, each labeled with
the Ingress as `namespace/name`.

## Public ports

A container can open TCP and UDP ports at the public addresses of its node. The kernel leads them
straight to the container, which sees the real address of the client. An administrator allows the
ports per namespace, by default none, and labels the nodes that may open them:

```bash
atellar nodes label edge-1 atellar.io/public=true
atellar namespaces allow-ports platform 80 443 443/udp 20000-20999
atellar deployments create my-proxy -n platform --image ghcr.io/acme/proxy:1 \
  --public-port 80/tcp --public-port 443/udp --public-port 20000-20999/tcp
atellar deployments list -n platform      # PUBLIC shows the addresses, PORTS the ports
```

- `--public-port` works for all workloads: `80` or `80/tcp`, `443/udp`, `8080:80` (public port 8080 is
  port 80 of the container), or a range, which keeps its numbers.
- `allow-ports` replaces the list of the namespace, and without ports empties it. It needs the scope
  `public_ports:write`, which only `admin` has: neither `deployer` nor `namespaces:write` includes it.
  Taking a port back closes it for containers that run.
- Ports 22, 7440-7475, 51820 and 51900-51999 belong to SSH and Atellar and are refused.
- The containers run only on nodes with the label and a public address of their own; the global IPv6
  addresses of the node work, too. A node behind NAT is never chosen. On a node with
  `atellar.io/ingress=true` the ports 80 and 443 and those of the TCP Ingresses are taken. If you create
  a TCP Ingress for a port that a container on that node already has, the container keeps it.
- One node never runs two containers with the same public port and protocol. A container without a node
  is pending, and `atellar containers get` says why: no labeled node, only nodes behind NAT, or which
  port is taken. (It names the other container only within the same namespace.)
- A rolling update starts new containers on nodes where the ports are free. If there is none, it removes
  one old container first and goes on when its replacement is ready, so **with one node there is a short
  interruption** while the new container starts and its image is pulled. To avoid it, label one node more than there are
  replicas. Changing the ports of a Deployment is a rolling update; a standalone container is replaced.
- [NetworkPolicies](#networkpolicy) apply: `--allow-from cidr:203.0.113.0/24,port:tcp/443` sees the
  address of the client, and the port is that of the container. Containers of the same node come from
  the address of the node.
- Private namespaces can have public ports; everything else about them stays cut off. A client whose
  address lies in the CIDR of the namespace itself gets no answer.
- Containers reach public ports like the internet does, so not from namespaces with `--egress=false`.
  Processes on the node itself do not reach the public ports of its own containers.

### Run your own ingress

With public ports a proxy, a mail server or a game gateway is an ordinary workload. Point
`proxy.example.com` at the addresses of your public nodes; the proxy decides where the traffic goes and
reaches its targets by name:

- `<service>.<namespace>` for Services of Default namespaces;
- `<service>.<namespace>` of a Private namespace once an [AccessGrant](#accessgrant) in it lets the
  proxy in.

Use a DaemonSet to run the proxy on every public node. Give it a readiness probe, and take the node
addresses from `public_addresses` in its status to keep your DNS records current. The built-in ingress
can stay on other nodes.

## NetworkPolicy

Only in Default namespaces; Private namespaces are isolated already. Without policies everything
between Default namespaces is allowed. A policy selects containers by label and restricts their
ingress, egress or both:

```bash
atellar network-policies create db-only-web -n shop --selector app=db \
  --allow-from label:app=web,port:tcp/5432
```

Each `--allow-from` / `--allow-to` is one rule of comma-separated items: `label:k=v` (peer
containers, in the policy's namespace unless `namespace:k=v` selects namespaces by label),
`cidr:PREFIX`, `port:tcp/N`, `port:udp/N`. `--deny-ingress` / `--deny-egress` restrict a direction
without rules.
The Manager compiles policies into address sets; agents enforce them statefully with nftables at
the source node.

## AccessGrant

A Private namespace is cut off from all others. An AccessGrant in it opens chosen Services to
containers of one Default namespace, for example to a proxy of yours that serves many customers:

```bash
atellar access-grants create edge -n cust-48 --from platform --from-selector app=my-proxy \
  --service web --service db:5432
```

- The proxy connects to `web.cust-48.atellar.internal`. The kernel of the nodes carries the traffic
  like that of a local Service: balanced over the ready containers, over any path, TCP and UDP.
- It works in this one direction, for the named Services and ports (`NAME[:PORT]`) and for the
  containers that match `--from-selector` (all without it). Grants add up. Everything else stays cut
  off: other namespaces, other containers of the same namespace, other ports, and Private namespaces
  that use the same addresses.
- New, moved and restarted containers are covered without a change. Creating or deleting a grant
  reaches the nodes at once, and deleting one also cuts the connections that are open.
- It needs the scope `access_grants:write` in the Private namespace. No built-in role but `admin` has
  it: `deployer` and `network:write` do not include it. The same holds for an AccessGrant in the
  template of a [custom kind](operators.md).
- The grant is itself the permission to come in, since Private namespaces have no NetworkPolicies. The
  egress policies of the source still apply: allow the Private namespace with a namespace selector
  that matches its labels.

Behind it, each container of a granted Service gets a second address pair, its alias, from the pool of
the Default namespaces (`alias_ipv4`, `alias_ipv6` in its status), and a `vip` Service a second Service
IP (`granted_ipv4`, `granted_ipv6`). The node of the container translates them, and checks every packet
against the sources and ports of the grants. The container sees connections from `169.254.1.4` or
`fd00:a7e1::4`, not the address of the client, which may exist in its own network, too.
Source addresses cannot be forged: a node drops what a container sends with an address that is not its
own. A Manager that lost its state gives out new aliases, which ends the open connections of grants.

## Flows

Agents record flows and drops (with a reason) in eBPF and send them through the Manager to the Hub:
`atellar flows [-n NAMESPACE] [--container NAME] [--node NODE] [--watch]`.

## Ports

| Port | Where | Reached by |
|------|-------|------------|
| TCP 7440 | Hub | CLI, integrations, Managers |
| TCP 7441 | Manager | its nodes (agents, DNS, ingress) |
| UDP 51820 | every node | other nodes (WireGuard) |
| UDP 7474 | every node | the Manager and other nodes (probes) |
| UDP 51900-51999 | relay nodes | nodes whose pair is relayed |
| TCP 80, 443 and every TCP Ingress port | ingress nodes | clients |
| [public ports](#public-ports) of containers | nodes labeled `atellar.io/public=true` that run them | clients |

UDP 7472 (encapsulation), TCP 7473 (origin tunnels) and TCP 7475 (ingress metrics) only run over the
backbone. Containers reach none of these: on their own node they reach only the DNS server, and other
nodes only the way the internet does.
