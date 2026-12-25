# Atellar Architecture

Atellar hosts containers across many clusters. What we build: veth pairs, eBPF programs, a WireGuard backbone, internet egress, DNS, ingress and the control components. No Linux bridge, no VXLAN/Geneve devices, no third-party overlay. The current code is only a reference: no backward compatibility, it can be changed or removed freely.

Principles: Rust only, least code for the best result, no needless abstraction, reuse code within the project and well-known libraries instead of writing duplicate code. In the data plane, use what the kernel already does (VRF routing, conntrack, nftables) instead of re-implementing it in eBPF.

## Dependencies

No external runtime components: a node needs only the kernel and containerd. No iproute2, `nft`, `wg` or other binaries are executed; everything is done over netlink and bpf syscalls from Rust. No C code of our own; the release binaries are static (musl).

Allowed libraries (widely used, maintained upstream, permissive licence, no OpenSSL). Anything else needs a clear reason and review before it is added:

| Need | Crate |
|------|-------|
| async runtime | `tokio` |
| eBPF programs, load, maps, attach | `aya-ebpf`, `aya` |
| links, routes, VRF, neighbors, rules | `rtnetlink` |
| WireGuard configuration | `genetlink`, `netlink-packet-wireguard` |
| nftables | own netlink encoder in `crates/nft`, on `netlink-sys` |
| containers | `containerd-client`, `oci-spec` |
| API | `connectrpc`, `buffa` |
| HTTP | `hyper`, `axum` |
| TLS, certificates | `rustls` with `aws-lc-rs` (the only crypto provider), `rcgen`, `x509-parser` |
| ACME | `instant-acme` |
| DNS messages | `hickory-proto` |
| PostgreSQL | `sqlx` |
| syscalls (`SO_BINDTODEVICE`, `SO_MARK`, ...) | `nix`, `socket2` |
| CLI | `clap` |

Versions live in the root `Cargo.toml`, `Cargo.lock` is committed, Dependabot proposes updates, and `cargo deny` checks vulnerabilities, licences and sources in CI (`deny.toml`).

# Namespaces

The **namespace** is Atellar's core scoping object, same idea as a Kubernetes namespace (not Kubernetes, not a Linux network namespace). Every object except cluster-wide ones (Node, Cluster, Namespace, roles) lives in exactly one namespace. How namespaces are used is up to the operator (per team, per customer, per environment, ...); Atellar has no tenant concept.

- **Namespaces are global, not per cluster.** Defined once in the Hub; namespace `A` in cluster 1 and namespace `A` in cluster 2 are the same namespace with the same type, CIDRs and ID.
- Network type, fixed at creation and **never changeable**: **Default** or **Private**.
- **Default**: all Default namespaces allocate from one global pool. An IP is unique across every Default namespace, node and cluster.
- **Private**: own CIDR(s). Its IPs may overlap with any other namespace, Private or Default (two Private namespaces can both use `10.12.44.3`, even on the same node).
- **Namespace ID**: users use the name (string). The Hub also assigns a `uint32` ID, globally unique, never reused, `0` reserved. The data plane uses the ID (map keys, packet header).
- Node-local identifiers (netns, ifindex, veth names, cgroup ids) **never leave the node**.

## IP uniqueness

| | same namespace | other Default namespace | other Private namespace |
|---|---|---|---|
| IP in a Default namespace | unique (all clusters) | unique (all clusters) | may overlap |
| IP in a Private namespace | unique (all clusters) | may overlap | may overlap |

## Reachability

| From \ To | same namespace | other Default namespace | other Private namespace | internet |
|---|---|---|---|---|
| Default | allowed | allowed by default, restricted by NetworkPolicy | **never**, except Services opened by an AccessGrant | allowed (namespace setting) |
| Private | allowed | **never** | **never** | allowed (namespace setting) |

Private namespaces are isolated by construction (own routing domain, see Data Plane), so NetworkPolicy applies to Default namespaces only. The one way in from other namespaces is an [AccessGrant](#accessgrant). Ingress traffic (from the internet through the ingress) can reach both types.

## IP allocation

Uniqueness spans clusters, so the Hub owns the address space and hands each cluster address blocks per namespace (Default blocks from the global pool, Private blocks from the namespace's CIDRs). The Manager allocates container IPs from its blocks and asks for a new block when one runs low; it keeps allocating while the Hub is down until its blocks run out. A freed IP is not reused for 10 minutes.

## Dual stack

Every namespace has an IPv4 and an IPv6 CIDR; every container gets one address of each. Neither family can be disabled.

# Components

A cluster is not a process and not a set of special nodes. It is only a logical name for the nodes connected to the same Manager.

| Component | Command | Runs where | Role |
|-----------|---------|------------|------|
| Hub | `atellar hub run` | Outside every cluster, never on a node | Multi-cluster brain: placement, namespaces, IP blocks, identity, authz, global objects, API for CLI/WebUI |
| Manager | `atellar manager run` | Outside the cluster, never on a node | Brain of one cluster: scheduling, node lifecycle, path computation, route/endpoint sync |
| Agent | `atellar agent run` | Every node | Worker: runs containers, eBPF data plane, WireGuard, health checks, logs, metrics |
| DNS | `atellar dns run` | System DaemonSet on every node | Namespace-aware resolver fed by the Manager |
| Ingress | `atellar ingress run` | System DaemonSet on ingress nodes | HTTPS entry point, Let's Encrypt, routes to any cluster |
| WebUI | separate app (`web/`) | Anywhere | Admin UI, talks only to the Hub API |
| CLI | `atellar <verb>` | Operator machine | The one and only CLI |

One `atellar` binary covers every role (crate `crates/cli`; see `layout.md`). Hub and Manager run as service processes in production; Docker is only for the local test suite.

Rules:

- **Every node is a worker.** No master node, no promotion, no Hub/Manager on a node.
- **The brain is never a node.** A Manager host does not run `atellar agent` and cannot run workloads.
- Nodes only talk to their Manager. Managers talk to the Hub. Nodes never talk to the Hub.

SOC: Hub decides *which cluster*, Manager decides *which node* and everything inside the cluster.

## State and high availability

| | Hub | Manager |
|---|---|---|
| Store | PostgreSQL (required) | PostgreSQL, or memory |
| Replicas | 1 (default) or N behind any load balancer, all active (stateless processes); a Manager streams to one of them, which announces that in Postgres, and the others relay to it (Manager messages, logs) or gather from all (flow watches) | 1 (default) or N with Postgres; one leader via a lease in Postgres, standbys reject streams with the leader's address (`Atellar-Leader` header) |
| Memory store | PostgreSQL only | exactly 1 replica, rebuilt on restart |

- Neither process keeps long-lived local state (no local files, nothing that must survive a restart).
- Agents are the source of truth for what runs on their node and re-report full state on reconnect, so a Manager on the memory store recovers its cluster, even while the Hub is down.
- Default setup is one Hub + one Manager per cluster with one command each; HA (e.g. 3 replicas + a cloud load balancer) is the admin's choice and needs no extra Atellar component.

## Failure behaviour

| Down | Keeps working | Pauses |
|------|---------------|--------|
| Manager | All traffic, DNS (last known records), ingress, local path failover, running containers | Scheduling, new containers, route/endpoint propagation |
| PostgreSQL | As for the role that uses it; everything reconnects by itself | Writes |
| Hub | Everything inside each cluster, Manager restarts | New namespaces, new IP blocks, cross-cluster changes, API/WebUI, joins |

Target: Manager restart + full cluster resync < 30s. The data plane has no timeout.

The agent restores its node's network (nftables table, veths, routes, rules, filters, WireGuard peers) when the kernel reports that somebody else changed it, at once and then at a growing pace (1s to 30s) while the other one keeps on, and completely every 30s.

## Transport

gRPC everywhere, one schema: services and messages are defined in protobuf (`api/atellar/v1/`); the Rust code is generated when the crate `atellar-api` is built. No separate REST/JSON API.

| Link | Protocol | Shape |
|------|----------|-------|
| Hub <-> Manager | gRPC | one bidirectional stream (Manager dials Hub) |
| Manager <-> Agent | gRPC | one bidirectional stream (Agent dials Manager) |
| Manager <-> DNS, Ingress, other system workloads | gRPC | one bidirectional stream (workload dials Manager with its workload API key) |
| CLI -> Hub | gRPC | unary calls + server-streaming watches |
| WebUI -> Hub | Connect (gRPC-compatible, from the same protobuf) | unary calls + server-streaming watches |

- **Bidirectional stream**: the dialing side opens one long-lived stream and both sides push messages on it: commands and desired state down, reports, heartbeats and events up. On (re)connect the parent sends a full snapshot, then only deltas; each message carries a revision so the child can tell where it stands.
- **Workloads**: a system workload (DNS, ingress) opens its stream to the Manager of its cluster, sends a subscribe message naming what it needs (DNS: records; ingress: routes, backends, certificates), receives a snapshot, then changes. Same mechanism as agents, just a narrower subscription and narrower permissions. Normal user containers have no Manager connection.
- **WebUI**: browsers cannot speak native gRPC. The Hub serves gRPC, gRPC-Web and Connect on the same port from the same handlers (`connectrpc`), and the WebUI uses the generated TypeScript client (`@connectrpc/connect-web`). Browsers also cannot run bidirectional streams, so the WebUI uses unary calls and server-streaming watches; nothing else needs bidi from the browser. Under the hood this is HTTP, but there is no hand-written HTTP API.
- All links use TLS with the pinned Atellar CA and bearer API keys in metadata.

## External integrations

Atellar is the runtime; other software (a hosting panel, billing, CI) drives it through the Hub API. That is the main way containers get created, not manual CLI use.

- The Hub's public API is the same gRPC services the CLI and WebUI use. Thanks to Connect, every method is reachable three ways on one port:
  - **gRPC**: generated clients for any language, from the `.proto` files
  - **Connect/JSON**: plain HTTP `POST /atellar.v1.<Service>/<Method>` with a JSON body, works with `curl` or any HTTP library, no gRPC tooling needed
  - **gRPC-Web**: browsers
- Server-streaming watches (e.g. container status changes) work over all three, so an integration can follow what happens instead of polling.
- An integration authenticates as an **Automation** identity with an API key, limited by role bindings (e.g. may create/delete namespaces and manage workloads, may not touch nodes or clusters).
- `Create` calls accept an optional `request_id`; a retried call with the same ID returns the original result instead of creating a duplicate.
- Rust programs use `crates/client`, and `crates/operator` to keep custom objects running; other languages use generated stubs or plain JSON.

# API, storage and objects

No YAML manifests and no `apply -f`. The API is typed: per kind `List`, `Get`, `Watch`, `Create`, `Update`, `Delete` as gRPC methods with typed protobuf messages; the CLI maps flags to those requests (`atellar deployments create --image ... --replicas 3`). It is still declarative where it matters: the database row holds the desired state (e.g. `replicas = 3`) and controllers reconcile towards it.

Storage: PostgreSQL behind one storage trait (`crates/store`), SQL migrations applied at start; an in-memory implementation of the same interface for tests and the memory-backed Manager; one conformance suite both must pass.

- One table per kind with typed columns; Postgres enums for statuses.
- IDs: prefixed text IDs (`node_...`, `ctr_...`, `dep_...`), names unique per namespace.
- `labels JSONB` (GIN index, used by selectors) and `annotations JSONB` (free-form notes for tools and humans, never interpreted; one column, keeps labels clean) on every user-facing table.
- Optimistic concurrency: `resource_version BIGINT`, updated on every write; `Update` with a stale version returns `ErrConflict`.
- Every write publishes on the event broker (`crates/events`), which feeds watches.

| Kind (table) | Lives in | Purpose |
|------|---------|---------|
| `namespaces` | Hub | name, ID, type, CIDRs, egress setting, runtime class |
| `clusters`, `nodes` | Hub (inventory), Manager (runtime) | labels, addresses, status, hardware |
| `containers` | Hub (spec), Manager (runtime) | one managed container |
| `deployments`, `daemonsets`, `jobs`, `cronjobs` | Hub | workload specs; Manager creates their `containers` |
| `services`, `ingresses`, `network_policies`, `access_grants` | Hub | networking |
| `configs`, `secrets` | Hub | data for containers (secret values encrypted) |
| `users`, `api_keys`, `roles`, `role_bindings` | Hub | identity and authorization |
| `join_tokens` | Hub | node and Manager admission |
| `ip_blocks` | Hub (blocks), Manager (allocations) | IPAM |
| `events` | Manager, forwarded to Hub | what happened to an object |

Placement: workload rows carry a cluster selector (labels such as `region=eu`, `tier=3`) plus resources; the Hub picks the best matching cluster and sets `cluster_id`. A Deployment runs in one cluster. A DaemonSet may select several clusters.

# Workloads

There are no pods: the unit is the container.

- **Container**: one container, restarted per `restart_policy` (`always`, `on-failure`, `no`): at once after the first crash, then with exponential backoff (1s to 5m, forgotten after 10m without a crash). A container that waits for a Config, a Secret or an image starts when it arrives.
- **Deployment**: desired replica count; scaling changes `replicas`, never creates loose containers. Rolling update (`maxSurge`, `maxUnavailable`), gated by readiness. Keeps the last 10 revisions; `atellar deployments rollback` rolls back. A rollout whose new containers crash three times or are not ready within the progress deadline (default 5m) stops, keeps the old containers, and returns to the last revision that worked, unless the Deployment turns that off, the current revision worked before (a changed Secret or Config broke it), or the same template failed before and was set again on purpose. Replica names: `<deployment>-<5 random chars>`.
- **DaemonSet**: one container per node matching its cluster and node selectors. Never rescheduled elsewhere.
- **Job**: runs to completion, `backoffLimit` retries, `parallelism`. **CronJob**: creates Jobs on a cron schedule, `concurrencyPolicy` (`Allow`, `Forbid`, `Replace`). Run by the Manager leader.
- **Health checks** (all workload kinds): `startup`, `liveness`, `readiness` probes of type `exec`, `http`, `tcp`, with `initialDelay`, `period`, `timeout`, `failureThreshold`. The agent runs exec probes in the container and network probes from the host through the container's VRF (`SO_BINDTODEVICE` + `SO_MARK`), so overlapping IPs never matter and NetworkPolicy never blocks them. Liveness failure restarts; readiness gates Service backends and rollouts.
- **Resources**: `cpu`, `memory` requests (scheduling) and limits (enforced, cgroup v2), `pids`, optional `bandwidth`.

## Node failure

The goal: traffic leaves a silent node within seconds, a lost node's work moves elsewhere after a minute, and the same replica never runs twice, even if that means that it does not run at all for a while.

1. An agent pings its Manager every second, and the Manager answers. A node that is silent for 3s is `NotReady` and leaves Service backends, DNS and ingress at once, unless its peers still reach it over the backbone: then only its way to the Manager is cut and its containers keep their traffic. When less than half of the nodes are heard, or in the first 15s after a Manager started, the Manager doubts itself and waits 15s.
2. **Lease**: with each answer the Manager grants the node a lease of `nodeLostAfter` (per cluster, default 60s, at least 40s). It replaces nothing earlier than that after it **got** the ping. The node counts from when it **sent** the ping and stops its reschedulable containers a margin earlier (**self-fencing**): a third of the lease, at least 20s, so after 40s by default. No clocks are compared. The Manager grants only to a node that got its previous answer, because a one-way link must not keep a lease alive on one side only.
3. A node without the Manager asks its peers over the backbone. Two things renew its lease:
   - **A peer speaks for it**: the peer hears the node, is heard by it, and names it in its own pings to the Manager, which grants them. The lease then counts from when the peer sent that ping, and the Manager does not replace a node that somebody spoke for within the lease.
   - **More than half of the cluster's nodes, itself included, have had no contact with the Manager for 15s.** The Manager declares nodes lost only while it hears from at least half of them, and stops counting a node 10s after its last contact, so both cannot be true at once: this Manager replaces nothing. The lease counts from 3s ago, the age that an answer may have. A cluster of one node never fences.
4. A node that nobody spoke for during its whole lease is `Lost`, if the Manager counted at least half of the nodes during all of that time. A Manager that just started, or took over as leader, waits a whole lease first, as it does not know what was granted before; a leader that cannot renew its own lease in the store for 12s (of 15s) steps down. Deployment replicas, Job containers and Containers with `failurePolicy: Reschedule` (the default) are recreated elsewhere with new names and IPs. DaemonSet containers and Containers with `failurePolicy: Stay` are never moved and never fenced.
5. A fenced node starts its containers again only when the Manager grants a lease **after** it sent the current desired state; peers cannot unfence it.

| Situation | Nodes | Manager |
|---|---|---|
| Manager down, for any time | keep running: more than half have no contact | replaces nothing |
| One node isolated | fences itself after 40s | replaces after 60s |
| A node cut off from the Manager only | keeps running: a peer speaks for it | `NotReady`, replaces nothing |
| Partition in halves | the side with the Manager goes on; the other one fences itself, unless it has more than half of the nodes | replaces the other side, unless it hears less than half |
| One-way loss | as cut off, whichever direction is lost | as cut off |
| Leader changes | keep running | the new leader waits a whole lease |

The price of safety: when more than half of the nodes die at once, nothing is replaced until they return or the operator confirms their end with `atellar nodes delete`. The rule covers nodes that run: an agent that is stopped for longer than the lease while its containers go on, or a paused VM, cannot fence.

When `nodeLostAfter` changes, a longer lease is stored before it is granted, and a shorter one counts only once the node confirmed it, so the two sides never disagree in the dangerous direction.

6. When a lost node returns it reports its containers; those that were replaced are deleted, the rest go on, and the node becomes `Ready`. A Manager that lost its state gets its nodes from the Hub and waits up to 30 seconds for their containers. It takes over only those that a workload in the Hub makes exactly like this, with addresses of their namespace: a node cannot invent containers to get their Secrets. Their old IPs are only reused after the 10 minute cooldown.

# Networking

## Backbone

Nodes live in different networks/locations (e.g. İzmir and İstanbul). Most have a public IP, some don't (internal nodes, VMs on a bare-metal host behind NAT). Some share a private underlay. Nothing is configured: a node is installed and discovery finds its paths.

### Node addressing

- Every node gets one **backbone IP** (IPv4 `/32`, Hub-allocated, from `100.64.0.0/10`) on a dummy interface. The backbone is internal; WireGuard endpoints themselves may be IPv4 or IPv6.
- All node-to-node packets use backbone IPs as outer source/destination. The path is only a kernel route for the peer's backbone IP.
- WireGuard `AllowedIPs` contain backbone IPs only, never container IPs, so overlapping IPs never confuse WireGuard.

### Segments

A **segment** is a set of nodes that reach each other directly over a private underlay (e.g. `{A,B,C}`, `{D,E,F}`, `{G,H,I}`). Segments are independent of clusters, never configured, found by discovery. Any node can join from anywhere.

### Paths

Per node pair, the first path that works wins:

1. **underlay**: same **trusted** segment → `route <peer backbone ip> via <peer underlay ip>`
2. **wireguard underlay**: same untrusted segment → WireGuard with the peer's underlay address as endpoint
3. **wireguard direct**: at least one side reachable (public IP, or a NAT mapping opened by hole punching)
4. **wireguard relay**: via a relay node when neither side is reachable

No dedicated relay server: any node with a public IP labeled `atellar.io/relay=true` can relay (no node relays unless labeled); the Manager picks one per pair (lowest latency, spread).

**Relays never decrypt.** A relay forwards WireGuard UDP packets as they are, so the WireGuard session is end to end between the two nodes and the relay only sees ciphertext:

- The Manager assigns the pair a UDP port on the relay (e.g. `relay:51900` for A↔B) and pushes it to the relay and both nodes.
- A sets B's WireGuard endpoint to `relay:51900`, B sets A's to the same; the relay agent copies packets between the two registered endpoints.
- No extra encapsulation and no MTU loss. First implementation: a UDP loop in the agent; later, if needed, an XDP program on the relay that rewrites the UDP destination and returns `XDP_TX`.

**Segments are untrusted by default.** A segment carries plain (unencrypted) encapsulated traffic only when an operator marks it **trusted**; otherwise nodes inside it still use WireGuard over the private underlay. Trusted means "I trust everything on this L2/L3 network": the encapsulation header is not authenticated, so anyone who can send packets on a trusted underlay can inject into any namespace.

### Discovery

Automatic on join:

1. Agent reports interface addresses and its WireGuard public key to the Manager.
2. A node with a direct WireGuard path to a NAT'd node sees that node's mapped endpoint on the handshake (`wg show endpoints`) and reports it (only for direct paths: through a relay or underlay it is no NAT mapping). The NAT'd node's Manager publishes the mappings in `NodeStatus.nat_endpoints`, so Managers of other clusters can plan hole punching too; the endpoint most peers report comes first. NAT'd nodes keep mappings open with `PersistentKeepalive`.
3. Manager sends each agent the addresses/endpoints of the peers it needs.
4. Agents probe peers' candidate addresses with a UDP echo on port 7474 (`ATLP` + 8 bytes, answered unchanged, from the address it was sent to) and hole-punch NAT'd peers from both sides at once: each side's WireGuard sends to the other's mapping. A NAT whose firewall confirms an unsolicited packet in conntrack before the other side's mapping exists breaks this (the mapping gets another port); common home routers drop such packets first.
5. Manager builds segments, picks a path per pair (trusted underlay > wireguard underlay > direct > relay), pushes it with its path type. Agents program WireGuard peers, backbone routes and the `nodes` map.
6. Segments and paths go to the Hub; WebUI/CLI show them with health and allow overrides (pin path, choose/forbid relays, untrusted segment, disable peer). Overrides live in the Hub.
7. Agents probe every peer's backbone IP over its path (port 7474, every 5s; up while one of the last three answered) and report health. The Manager re-plans from it: a hole punch not up within 30s relays for 10 minutes, then is tried again.

A node with no public IP and no shared underlay needs at least one public node in its cluster. Cross-cluster pairs (pairs sharing a namespace, and ingress nodes ↔ nodes hosting backends of an Ingress) follow the same flow, coordinated by the Hub.

## Data plane

### Platform support

Every current mainstream distro with its stock kernel: Ubuntu 22.04+, Debian 12+, RHEL/Rocky/Alma 9+, Fedora, Alpine, Arch, Gentoo, ...

- Minimum kernel **5.10** (`bpf_redirect_peer`, `bpf_redirect_neigh`, in-tree WireGuard, VRF, cgroup v2 socket hooks). Features from newer kernels (TCX, user namespaces with idmapped mounts) are used when present.
- Programs read packet/socket data only → no CO-RE/BTF dependency, one prebuilt object for every kernel. Written in Rust (`aya-ebpf`), built with the workspace and embedded in the binary.
- Attach with TCX on ≥ 6.6, `clsact` otherwise.

### Code layout

Full layout and package rules: `layout.md`. Networking parts:

- `crates/datapath-ebpf`: the eBPF programs
- `crates/datapath-abi`: map layouts and constants shared by the programs and the loader
- `crates/datapath`: loader, maps (including socket LB maps), attach
- `crates/endpoint`: container veth, addresses, routes, neighbors
- `crates/backbone`: WireGuard, backbone routes, probing, hole punching, relay forwarder
- `crates/topology`: segments and path choice
- `crates/nft`: the one nftables table Atellar owns (zones, NAT, service DNAT fallback, policy sets)
- `crates/origin`: ingress tunnel listener (agent) and dialer (ingress)
- `crates/policy`: NetworkPolicy compiler

### Routing domains (VRF)

A **routing domain** is one VRF device per node with its own table:

- **Default domain**: one VRF shared by all Default namespaces (their IPs never overlap, cross-namespace traffic is allowed by default and filtered by policy).
- **Private domain**: one VRF per Private namespace present on the node. No routes to anything else exist, which is what makes Private namespaces isolated; an [AccessGrant](#accessgrant) leads in through NAT.

Each VRF contains:

- the host side of each container veth (`atl<id>`), with `/32` and `/128` routes to it
- one `atl-tx<domain>` dummy device; routes for remote prefixes point at it
- a default route for internet egress (if the namespace allows it)
- the DNS address `169.254.1.53` / `fd00:a7e1::53` on the VRF device

The kernel does all routing inside a domain. eBPF only encapsulates what leaves the node and decapsulates what arrives.

### Container interface

- veth pair: `eth0` in the container netns, `atl<id>` in the host netns, no bridge, MTU **1329** (worst case need 1384, rest is headroom).
- IPv4: `default via 169.254.1.1 dev eth0 onlink`; IPv6: `default via fe80::1 dev eth0`. Static neighbor entries for both gateways; every host veth uses the fixed MAC `02:a7:e1:00:00:01`.
- Container MAC derived from its IPv4 address: `02:a7` + 4 bytes of IPv4 (`10.12.44.3` → `02:a7:0a:0c:2c:03`). Every container has an IPv4 address (dual stack is mandatory), so the same scheme covers IPv6 too. The agent writes the neighbor entries for both families from the IP alone; no ARP or NDP is needed between host and container.
- Container sysctls: `accept_ra=0`, `autoconf=0`, addresses added with `nodad`.

### Anti-spoofing

`from_container` drops, for both families:

- source IP not equal to the container's assigned IPv4/IPv6 (link-local `fe80::` derived from the MAC is allowed for NDP)
- source MAC not equal to the container's MAC
- IPv6 Router Advertisements, Redirects, and NDP messages for addresses the container does not own
- DHCP server traffic

### Encapsulation

```
outer IPv4 (backbone src -> backbone dst) | UDP (dst 7472) | atellar header | inner IPv4/IPv6 packet
```

| Field | Size | Value |
|-------|------|-------|
| magic | 2 | `0xA7E1` (fixed forever) |
| version | 1 | `1` |
| flags | 1 | bit 0: inner is IPv6 |
| namespace_id | 4 | destination namespace ID |

UDP source port = hash of the inner flow. Overhead 36 bytes.

### Maps

| Map | Key | Value | Written by |
|-----|-----|-------|------------|
| `endpoints_local` | host veth `ifindex` | `{namespace_id, ipv4, ipv6, mac}` | Agent |
| `domains` | `atl-tx` `ifindex` | `{domain_id, zone}` | Agent |
| `ns_vrf` | `namespace_id` | `{vrf_ifindex, slave_ifindex, atl_tx_ifindex, zone, flags}` (all Default namespaces → Default VRF; flag `STACK` = decap through the stack) | Agent |
| `remote` (LPM trie) | `{domain_id, prefix}` | `{node backbone ip, namespace_id}` | Agent, from Manager |
| `nodes` | backbone ip | `{path_type, ingress_ifindex}`: known node, validates decap source and arrival interface | Agent, from Manager |
| `cgroup_domain` | container cgroup id | `domain_id` (socket LB key) | Agent |
| `flows` (ring buffer) | | flow/drop records | eBPF |

`domain_id` = namespace ID for Private domains, reserved `1` for the Default domain.

`zone` is a **node-local** conntrack zone (`1..65535`, conntrack zones are 16 bit while namespace IDs are 32 bit). The agent assigns one to every domain present on the node and frees it when the domain leaves the node; like every node-local identifier it never leaves the node.

### Packet path

- `from_container` (host veth ingress): anti-spoofing, bandwidth (token-bucket policer), flow record, `skb->mark` = the domain's zone, `TC_ACT_OK`. The kernel routes in the VRF: local container → its veth; remote → `atl-tx`; else internet egress.
- `to_remote` (`atl-tx` egress): `remote[{domain, dst}]` → push outer headers with `bpf_skb_adjust_room(BPF_ADJ_ROOM_MAC, ENCAP_L3_IPV4 | ENCAP_L4_UDP)` (GSO packets stay GSO; WireGuard segments them; outer UDP checksum 0) → `bpf_fib_lookup` (main table) → by `nodes[peer].path_type`: WireGuard paths `bpf_redirect(wg_ifindex, 0)` (L3 device, the kernel drops the MAC header), trusted underlay `bpf_redirect_neigh`. Underlay/WireGuard/relay routes stay plain kernel routes.
- `from_backbone` (WireGuard/underlay ingress): check port, magic, version; outer src must be in `nodes` **and** the packet must arrive on `nodes[src].ingress_ifindex`: WireGuard ingress is accepted because cryptokey routing (`AllowedIPs` = the peer's backbone IP) proves the source; underlay ingress only for peers whose path is `trusted underlay`. Anything else is dropped with reason `spoof`. Then strip outer headers and look at `ns_vrf[namespace_id]`:
  - **Private domains (fast path)**: `bpf_fib_lookup` with `ifindex` = a slave of the domain's VRF (the l3mdev rule selects the VRF table; works on 5.10, no `BPF_FIB_LOOKUP_TBID` needed) → `bpf_redirect_neigh` to the veth the kernel returns. Bypasses netfilter, which is fine: Private domains have no NetworkPolicy.
  - **Default domain (`STACK` flag)**: `bpf_redirect(atl_tx_ifindex, BPF_F_INGRESS)`, so the packet re-enters the stack on a VRF slave: raw prerouting sets the zone, conntrack sees the connection in the right direction, the forward hook applies policy, the kernel routes to the veth. Without this, the destination node never sees the SYN, treats the SYN-ACK as a new outbound connection, and an egress policy on the destination container drops replies.

Host processes on a node (agent origin listener, DNS, health checks) reach a domain present on that node by binding a socket to its VRF device (`SO_BINDTODEVICE`) and setting `SO_MARK` = the domain's zone; the same kernel routes and `atl-tx` encapsulation apply. Ingress nodes do not join VRFs (see Ingress).

### Conntrack zones

Overlapping IPs must never share a conntrack entry, so every packet gets its domain's zone before conntrack sees it, not only at NAT time:

```
chain raw_pre { type filter hook prerouting priority raw; meta mark & 0xffff != 0 ct zone set meta mark & 0xffff }
chain raw_out { type filter hook output     priority raw; meta mark & 0xffff != 0 ct zone set meta mark & 0xffff }
```

The mark comes from `from_container` (container traffic), from `SO_MARK` (host processes bound to a VRF) and from `from_backbone` before the `STACK` redirect (Default domain decap).

### Internet egress

- VRF default route leaks to the host uplink.
- nftables: connections leaving the domain to the uplink get the zone on their original direction only (`ct original zone`, decided at raw prerouting with a FIB lookup); their replies arrive unmarked in zone 0, where `masquerade` (IPv4) / NAT66 masquerade (IPv6) keeps identical address:port pairs of different domains apart. A both-direction zone would never match the replies. Masquerade stores the zone in `ct mark`.
- Reply: `meta mark set ct mark` → `ip rule fwmark <zone> lookup <VRF table>`.
- UDP 7472 is accepted on input only from WireGuard devices and trusted-segment interfaces (defense in depth next to the `from_backbone` check).

### Bandwidth and fairness

Per-container egress limit with a token-bucket policer in `from_container` (packets over the rate are dropped with reason `bandwidth`). EDT pacing does not work here: `from_container` runs at tc ingress and the forwarding path clears `skb->tstamp` (keeping it needs `BPF_SKB_TSTAMP_DELIVERY_MONO`, kernel 5.18+). CPU, memory, IO and pids via cgroup v2 limits keep neighbors from starving each other.

### Map sync

- Local: on container create/delete the agent sets up the veth, routes, neighbors, `endpoints_local`, then reports.
- In-cluster: Manager pushes `{domain, prefix} → node` to nodes hosting the same domain.
- Cross-cluster: Manager → Hub → other Managers with the same namespace → their nodes.
- Reconnect: full set, then deltas.

## Services

A **Service** gives a DNS name to the ready containers matching its selector in the same namespace, across all clusters. `mode` is fixed at creation:

- **`vip`** (default): a stable virtual IP pair (**ServiceIP**, IPv4 + IPv6) plus the DNS name.
- **`dns`**: no ServiceIP; the DNS name resolves to the addresses of the ready backends (like a Kubernetes headless Service). Cheapest option, works with every runtime, no LB state on nodes.

For `vip` Services:

- ServiceIPs come from the namespace's domain: Default Services from a global Default service pool (unique), Private Services from the namespace's own service CIDR (may overlap with other namespaces).
- **Fast path, socket LB**: eBPF cgroup hooks (`connect4/6`, `sendmsg4/6`, `recvmsg4/6`, `getpeername4/6`) rewrite the ServiceIP to a backend address when the application connects. Packets on the wire carry real container IPs, so routing, policy and encapsulation stay unchanged and there is no per-packet NAT.
- Key `{domain_id, serviceIP, port, proto}`; the domain comes from the caller's cgroup (`cgroup_domain` map: cgroup id → domain, node-local) or the socket's bound VRF (`bound_dev_if`, host process).
- **Fallback, kernel DNAT**: socket hooks only see sockets of the host kernel. gVisor (`runsc` handles `connect()` in its own netstack), Kata/microVM runtimes (guest kernel) and raw sockets never reach them, so their packets leave the container still addressed to the ServiceIP. The source node catches every packet whose destination is still a ServiceIP with nftables DNAT in the domain's zone; conntrack does the reverse translation. Socket-LB'd traffic never matches, so no runtime flag is needed:

  ```
  map svc_z17 { type ipv4_addr . inet_service : verdict; }      # one per domain
  chain svc_pre { type nat hook prerouting priority dstnat; ct zone 17 ip daddr . th dport vmap @svc_z17 }
  chain svc_z17_web { numgen random mod 3 vmap { 0 : jump web_b0, 1 : jump web_b1, 2 : jump web_b2 } }
  ```

  Updates are one atomic nftables transaction per change.
- Backend choice: random among ready backends, same-cluster backends first, other clusters as fallback (same order in both paths).
- Hairpin (a container reaches itself through its own Service): free with socket LB; on the DNAT path a `ct status dnat` + `ip saddr == ip daddr` rule SNATs to `169.254.1.2` / `fd00:a7e1::2`, so the reply comes back through the host.

## DNS

`atellar dns` is our own DNS server (`crates/dns`, on `hickory-proto`), a system DaemonSet with host networking on every node.

- Listens on `169.254.1.53` / `fd00:a7e1::53` (present in every VRF, `udp/tcp_l3mdev_accept=1`). Containers get it in `resolv.conf`.
- Identifies the asking container by the arriving interface (read-only access to the agent's pinned `endpoints_local` map), so answers are namespace-aware.
- Connects to the Manager with its workload identity and watches records (containers, Services); every change is pushed, no polling. Keeps serving the last records if the Manager is down.
- Names (defaults; domain and templates configurable by flags/env, e.g. `ATELLAR_DNS_DOMAIN`):
  - same namespace: `<name>.atellar.internal`
  - other namespace: `<name>.<namespace>.atellar.internal` (Default namespaces only; Private gets `NXDOMAIN`). A Service of a Private namespace has this name only for the containers an [AccessGrant](#accessgrant) lets in
  - `<name>` is a container (including generated replica names) or a Service; names are unique per namespace across both.
- Other names are forwarded to the node's upstream resolvers.

## Ingress

`atellar ingress` is our own HTTPS proxy (`crates/ingress`, on `hyper` and `rustls`), a system DaemonSet with host networking on nodes labeled `atellar.io/ingress=true`. Everything it does not do, a workload does with public ports of its own (nodes labeled `atellar.io/public=true`, ports allowed per namespace by an administrator).

Ingress is split in two tiers so ingress nodes never hold per-namespace state (a VRF per Private namespace with a public route would not scale to thousands of namespaces):

```
client ─TLS─► ingress (edge, L7 or L4)
                │  route: host/path or port → backends {node, namespace_id, ip, port}
                │  HTTP/2 CONNECT over mTLS (Atellar CA: the edge presents its ingress
                │  workload certificate, the origin its node certificate for the backbone IP)
                ▼  backbone (WireGuard or trusted underlay)
          agent origin listener (backend's node, <backbone ip>:7473)
                │  {namespace_id, ip} must be in endpoints_local, else 403
                │  socket bound to the local VRF, SO_MARK = zone
                ▼
            container
```

- **Edge** (`atellar ingress`): TLS, HTTP routing, ACME. Holds only the route table pushed by its Manager; no VRFs, no `remote` map.
- **Origin** (inside `atellar agent`, `crates/origin`): accepts tunnels only from identities with the `ingress` workload scope and only to endpoints on its own node, then splices bytes to the container through the local VRF (present because the container runs there). Multiplexed: one HTTP/2 connection per edge↔node pair, one stream per client connection.
- Ingress objects (`host`, `path` → Service + port) are global like namespaces, so every ingress instance in every cluster knows every route. A host belongs to the namespace that used it first, a wildcard with the hosts under it; to use it in another namespace, the caller needs `ingresses:write` in both. Traffic may enter any ingress node in any cluster; the Hub peers ingress nodes with the nodes hosting their backends.
- **L4 ingress**: `Ingress{protocol: tcp, port: N}` maps a public port on ingress nodes to a Service over the same tunnel (databases, non-HTTP protocols). Optional PROXY protocol v2 header so the backend sees the client address. UDP is out of scope for now.
- TLS: automatic Let's Encrypt (ACME HTTP-01 and TLS-ALPN-01, alternating on retries). One instance per hostname runs the ACME order under a Hub lease (`acme/<host>`, 2 minutes, renewed by the holder). Challenges are Configs `acme-<hash>` in the system namespace, so every instance in every cluster can answer them; the holder asks the ACME server to validate only once the challenge is back in its own feed. Certificates are Secrets `tls-<host>-<hash>` in the system namespace and set `certificate_ready` on the host's Ingresses. The Hub's `--acme-directory`, `--acme-email` and `--acme-ca` reach the ingress DaemonSet (the CA as a mounted Config).
- HTTP → HTTPS redirect, HTTP/2, WebSocket, configurable timeouts.

## NetworkPolicy

Applies only to Default namespaces (the API rejects it in Private ones). Default: everything between Default namespaces is allowed. A policy selects containers by labels and lists allowed ingress/egress peers (namespace selector, label selector, CIDR) and ports.

- The Manager **compiles** policies into flat rules: selectors resolved to IP sets per node.
- Agents apply them as nftables sets in the Default VRF's forward/output path, enforced at the source node, stateful via kernel conntrack (replies are allowed automatically). A policy change only swaps set contents.
- Stateful replies only work if the destination node's conntrack sees the connection from its first packet. That is why Default domain traffic is decapsulated through the stack (`STACK` flag, see Packet path) instead of the netfilter-bypassing fast path used for Private domains.

## AccessGrant

Object in a Private namespace that lets containers of one Default namespace (label selector) reach chosen Services and ports of it. One-way, additive. Scope `access_grants:write` in the Private namespace, in no group of scopes.

- **Aliases**: the Manager gives every container behind a granted Service a unique address pair of the Default domain (from the blocks of `atellar-system`, kept in its status), and the Hub gives a `vip` Service a ServiceIP pair of the Default service pool. For Default namespaces the Service is an ordinary one with the aliases as backends: routes, socket LB, encapsulation and path planning (source and target nodes of a grant form pairs) stay the same.
- **Exports**: the node of the container carries the Default domain and gets, per container, the open ports with the addresses that may connect. nftables translates `alias:port` into the container's domain (DNAT), and the source to `169.254.1.4` / `fd00:a7e1::4`, since the client's address may exist in the Private network.
- **Conntrack**: the original direction is in the Default zone, the reply in zone 0, where the SNAT ports keep containers with equal addresses apart. The `ct mark` names the target domain and gives replies their way back; a reply from another domain than that is dropped.
- **Every packet** of both directions is checked against the exports, not only the first one, so removing a grant cuts open connections.
- **Identity** is the source address: `from_container` drops everything a container sends with an address, MAC or neighbor announcement that is not its own, and nodes accept encapsulated packets only from the backbone.
- **Policy**: the grant is the ingress permission. Egress policies of the source see the target as its alias, with the labels of the Private container and namespace; they are applied at the source node and, compiled into the exports, at the target.
- **DNS**: the record carries the addresses it is visible to; everybody else gets `NXDOMAIN`.

## Flow visibility

- eBPF writes flow start/end and drop records (with reason: policy, spoof, no route, ...) to a ring buffer.
- The agent aggregates them per flow (bytes, packets, duration) and exports every 10s to the Manager, which forwards to the Hub.
- `atellar flows` and the WebUI query and stream them by namespace, container, Service or node. Agents also expose them as Prometheus counters.

# Config, Secrets and mounts

- **Config**: key/value or files, plain text.
- **Secret**: same shape, encrypted at rest in the Hub (AES-256-GCM envelope encryption, key from Hub config; rotation re-encrypts). Sent to a node only when a container there uses it, kept in memory/tmpfs on the node, never on disk.
- A container can mount a whole Config/Secret as files, single keys as files, and/or set env vars from whole objects or single keys, all at once.
- Mounts are only Config/Secret files. `hostPath` mounts are allowed only in the system namespace (log shippers, node tools). No persistent volumes yet.

# Observability

- **Logs**: the agent writes stdout/stderr to `/var/log/atellar/containers/<namespace>/<name>.log` (Docker json-file lines `{time, stream, log}`, rotated 10MB × 5, so log shippers' Docker parsers read it). `atellar containers logs [-f]` streams through Manager → agent. Shipping elsewhere (OpenObserve, Loki, ...) is a DaemonSet mounting `/var/log/atellar` via `hostPath`; Atellar ships nothing itself.
- **Metrics**: every component exposes `/metrics` (Prometheus). The agent covers the node and every container (cgroup v2 CPU/memory/IO/pids, per-veth traffic from eBPF, probe results). Manager and Hub expose scheduling, sync and API metrics.
- **Events**: `Event` objects (`type`, `reason`, `object`, `message`, `count`), kept for 1h in the Manager and forwarded to the Hub. `atellar events list` and `atellar events watch`.

# Security

## Identity

TLS everywhere with a pinned CA (kubeadm-style `sha256:` pin) and bearer API keys stored only as SHA-256 hashes, each with an expiry and a self-renew call.

- The Hub owns the single Atellar CA. It issues the Hub's and every Manager's server certificate; agents, DNS and ingress pin the same CA hash when they first contact their Manager.
- Every identity authenticates with a bearer API key:

| Identity | Issued by | Stored in |
|----------|-----------|-----------|
| User, Automation | Hub | `api_keys` (Hub) |
| Manager | Hub, on cluster registration | `api_keys` (Hub) |
| Node / Agent | Hub, on node registration (via the Manager) | `api_keys` (Hub) |
| Workload (DNS, ingress, other system DaemonSets) | Manager | Manager store |

- The admin token from config stays as the bootstrap / break-glass credential (mandatory).
- The Manager trusts the Hub. The Hub trusts a Manager's key but never identities inside a cluster. A container that wants to act on the cluster asks its Manager.

## Authorization

Actions are defined in code; each action is granted by one or more scopes (`map[Action][]Scope`).

- Node, Manager and workload principals have fixed scope sets in code.
- Nobody can hand out more than they have: whoever creates or changes a role, a role binding, an API key or a container with a role needs all its scopes in that namespace.
- An open watch, log or flow stream ends when its credential expires or is revoked, or the rights of its caller change.
- Users and automations get scopes from the database:
  - `roles`: `id`, `name`, `scopes TEXT[]`; built-in roles (`admin`, `viewer`, `deployer`) seeded by a migration, custom roles created through the API.
  - `role_bindings`: `subject_type`, `subject_id`, `role_id`, `namespace_id` (NULL = all namespaces).
- `Authorize(ctx, action, namespace)`: allowed if any binding of the principal that covers that namespace grants a scope listed for the action. Deny by default.
- Every write is recorded by the Hub in an `audit_log` table.

Identity != what identity could do!

## Joining

Join tokens are stored hashed, single or multi use, with expiry. Registration consumes the token, creates the node and issues its API key in one transaction.

1. Admin creates a join token in the Hub; the token carries a `cluster_id` (or a `kind = manager` for registering a new cluster's Manager).
2. `atellar agent join --manager <addr> --token <t> --ca-cert-hash sha256:...`: the agent pins the CA and calls `Register` on its Manager.
3. The Manager forwards `Register` to the Hub, which runs the transaction (validate, consume token, create node, issue API key) and returns the response through the Manager. Joins need the Hub online (rare, acceptable).
4. `atellar agent install` writes the run flags to `/etc/atellar/agent.env` and installs the `atellar-agent` service (systemd or OpenRC). The Hub (`hub install`) and Managers (`manager join`, then `manager install`) install the same way.

## Rotation

- API keys are short-lived (30 days) and renewed automatically at 2/3 of their lifetime through a self-renew call; server certificates are re-issued before expiry.
- WireGuard static keys rotate every 30 days with overlap (session keys already rotate every 2 minutes inside WireGuard).
- Admins can revoke or rotate any key, certificate or the secret encryption key from the Hub.

## Container isolation

Defaults for every container:

- cgroup v2 limits, `no-new-privileges`, minimal capabilities, default seccomp profile (blocks dangerous syscalls), AppArmor/SELinux default profile where the distro has one
- user namespaces (container root ≠ host root) when the kernel supports them
- per-namespace `runtimeClass`: `runc` (default) or **gVisor** (`runsc`, a user-space kernel that sandboxes untrusted code; recommended for Private namespaces of untrusted customers). gVisor containers use the same veth, routing, DNS and probes; `vip` Services reach them through the DNAT fallback, since socket LB cannot see gVisor's sockets.

# Upgrades

- eBPF maps are pinned under `/sys/fs/bpf/atellar`; an agent restart or upgrade keeps maps and running containers, and programs are swapped atomically (TCX link update / `tc replace`). Map layouts carry a version; a new agent migrates them on start.
- containerd keeps containers running while the agent restarts; the new agent re-adopts them by labels.
- Version skew: Manager and Agent may be one minor version behind the Hub. Upgrade order: Hub → Managers → Agents (rolling, node by node).

# WebUI

Separate app in `web/`, not embedded in the Hub; uses only the Hub API. Network settings in full detail: identity, keys, nodes, clusters, namespaces, segments/paths/WireGuard (auto-discovered, overridable), flows, policies, labels/annotations, all cluster-level settings. Runtime info is streamed live from the Hub.

tanstack-start, file router, shadcn (base: mira). Everything native shadcn; no custom components except the layout and a few truly special ones, otherwise wrapper components that group several shadcn components into a widget.

# Data plane testing

- eBPF programs get unit tests without VMs through `BPF_PROG_TEST_RUN` (`crates/datapath/src/tests.rs`): encapsulation (including GSO packets), decapsulation, the `spoof` drop (wrong source, wrong arrival interface), anti-spoofing, the Private fast path and the Default `STACK` path.
- The e2e topology (`crates/e2e`: Docker containers, Lima VMs or AWS spot instances) covers what needs real kernels: `bpf_redirect` into WireGuard, VRF lookups on the minimum kernel, conntrack zones with overlapping IPs on one node, Default egress policy with replies across nodes, the DNAT fallback with a gVisor container, origin tunnels (HTTP and L4), and relayed pairs (the relay must only see ciphertext).

# Out of scope (for now)

- Persistent volumes and object storage (later: S3 and Ceph)
- Autoscaling
- Load balancing algorithms beyond random + locality, session affinity
- Multi-cluster Deployments (one Deployment = one cluster)
