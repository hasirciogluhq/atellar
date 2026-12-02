# Atellar code layout

`plan.md` says what Atellar is. This file says where its code lives, how packages depend on each other, and where new code goes. Both describe the target; the current tree (below) is migrated to it as the plan is implemented.

## Sources

The layout follows what the Go team recommends and what comparable Go infrastructure projects do:

- Go team, [Organizing a Go module](https://go.dev/doc/modules/layout): commands in `cmd/`; server projects keep their logic in `internal/` ("keep packages in internal as much as possible").
- Russ Cox on [golang-standards/project-layout #117](https://github.com/golang-standards/project-layout/issues/117): that repo is not a Go standard; most Go projects do not put importable packages under `pkg/`.
- [Package names](https://go.dev/blog/package-names) and [Code Review Comments](https://go.dev/wiki/CodeReviewComments): short names, no `util`/`common`/`types`/`api`, no stutter (`store.Store` is fine, `store.StoreClient` is not).
- [Organizing Go code](https://go.dev/blog/organizing-go-code): avoid both grab-bag packages and many tiny ones.
- Comparable projects: Cilium and Tetragon (C eBPF in top-level `bpf/`, committed bpf2go output next to the Go loader), containerd and Talos (protobuf and generated code in `api/`), Incus (`cmd/` + `internal/` + public `client/`), Tailscale (few, coarse packages).
- [buf style guide](https://buf.build/docs/best-practices/style-guide/) (proto directory = proto package, last component is the version) and [Connect for Go](https://connectrpc.com/docs/go/getting-started) (`buf.yaml` / `buf.gen.yaml` at the root, `paths=source_relative`).

## Current tree (before migration)

```
cmd/atellar/                     main.go
cmd/atellar/internal/agent       node agent process            (2 files)
cmd/atellar/internal/cli         cobra commands                (12)
cmd/atellar/internal/host        install files, systemd units  (2)
cmd/atellar/internal/server      API server process            (2)
cmd/atellar/internal/workload    container lifecycle           (4)
pkg/api, pkg/api/watch           api.Interface, errors, watch  (3, 2)
pkg/apis/core/v1                 API types, validation         (3)
pkg/apiserver                    api.Interface implementation  (4)
pkg/apiserver/{apiservertest,containers,jointokens,nodes,registry}   (1 file each)
pkg/auth, pkg/auth/{authn,authz,token}                         (2 each)
pkg/client, pkg/client/informer                                (2, 2)
pkg/config/{agentconfig,ctlconfig,serverconfig}                (2 each)
pkg/controller/nodelifecycle                                   (2)
pkg/events                                                     (2)
pkg/network/{ipam,netns,overlay}                               (2, 3, 5)  VXLAN, iproute2 via exec
pkg/node/hardware                                              (3)
pkg/pki, pkg/pki/pkitest                                       (2, 1)
pkg/runtime/containerd                                         (2)
pkg/scheduler                                                  (2)
pkg/storage, pkg/storage/{memory,storagetest}                  (1, 2, 1)
pkg/storage/postgres/{db,migrations,queries}                   (6 + sqlc output)
pkg/transport, pkg/transport/{grpc,http}/{client,server,wire}, pkg/transport/tcp   (1-3 each)
pkg/version
scripts/release/                 build, package, install scripts
docs/                            user docs of the current software
```

About 16.5k lines of Go in 48 packages, 42 of them under `pkg/`.

### Assessment

Clean and consistent for what it does, but it follows the 2014 Kubernetes style and does not fit `plan.md`:

1. **Everything is public.** All 42 `pkg/` packages are importable by anyone, although the only intended public Go API is the client. Every refactor is formally a breaking change, and nothing tells a reader which packages are internal.
2. **Too many tiny packages.** `apiserver/{containers,jointokens,nodes,registry}`, `transport/*/{client,server,wire}`, `config/*`, `auth/{authn,authz,token}` are one or two files each. They cost import paths, exported names and indirection without isolating anything.
3. **Three transports for one API.** HTTP/JSON, gRPC with a JSON codec and a TCP stub. The plan has one: protobuf services served as gRPC, Connect and gRPC-Web from the same handlers.
4. **Confusing names.** `pkg/api` next to `pkg/apis`; `api` is one of the names the Go blog lists as meaningless.
5. **Role logic hidden under `cmd/`.** `cmd/` should only build the binary.
6. **No place for the plan's parts:** protobuf, eBPF C, WebUI, Bun e2e tests and VM tools.

Verdict: rewrite to the target layout as part of the plan, not as a separate cleanup.

## Target tree

```
atellar/
├── cmd/atellar/main.go           only calls cli.Execute(); nothing else lives in cmd/
├── api/                          protobuf API (buf module root) + committed generated Go
│   └── atellar/v1/               package atellar.v1: one .proto per kind (namespaces.proto, deployments.proto, ...)
│       ├── *.pb.go               protoc-gen-go output
│       └── atellarv1connect/     protoc-gen-connect-go output
├── client/                       public Go client on top of api/ (the only public package besides api/)
├── bpf/                          eBPF C sources
│   ├── include/                  shared headers (packet parsing, maps, constants)
│   └── *.c                       one file per attach point group (container.c, backbone.c, sock.c)
├── internal/
│   ├── cli/                      cobra tree, one file per noun (namespaces.go, deployments.go, ...), CLI contexts
│   ├── hub/                      Hub process: Connect/gRPC handlers (one file per kind), placement, namespace
│   │                             and IP block allocation, Manager streams, audit log
│   ├── manager/                  Manager process: agent and workload streams, leader lease, path pushes
│   │   ├── scheduler/            node selection (pure, table-tested)
│   │   ├── topology/             segments and path choice per node pair, relay assignment (pure)
│   │   └── controller/           one file per controller: deployments, daemonsets, jobs, cronjobs, nodes
│   ├── agent/                    Agent process: Manager stream, reconcile, container lifecycle, probes, logs,
│   │   │                         metrics, fencing
│   │   └── runtime/              containerd client, runc/runsc runtime classes
│   ├── dns/                      namespace-aware DNS server
│   ├── ingress/                  edge proxy, ACME, L4 listeners
│   ├── network/                  node networking used by agent, dns and ingress
│   │   ├── datapath/             bpf2go output (committed), loader, pinned maps, attach
│   │   ├── endpoint/             container veth, addresses, routes, neighbors, sysctls
│   │   ├── backbone/             WireGuard, backbone routes, probing, hole punching, relay forwarder
│   │   ├── nft/                  the one Atellar nftables table: zones, NAT, service fallback, policy sets
│   │   ├── origin/               ingress tunnel: listener (agent side) and dialer (ingress side)
│   │   └── policy/               NetworkPolicy compiler (Manager) to per-node rule sets (applied by nft)
│   ├── store/                    storage interface used by hub and manager
│   │   ├── memory/
│   │   ├── postgres/             pgx implementation
│   │   │   ├── migrations/       SQL migrations, embedded with go:embed
│   │   │   ├── queries/          sqlc input
│   │   │   └── db/               sqlc output (committed)
│   │   └── storetest/            conformance suite both stores must pass
│   ├── auth/                     API keys, authn interceptor, actions/scopes, Authorize
│   ├── pki/                      CA, certificates, CA pinning
│   │   └── pkitest/
│   ├── ipam/                     address blocks and allocations, cooldown (pure)
│   ├── stream/                   snapshot + delta + revision protocol shared by all bidi streams
│   ├── events/                   in-process broker that feeds watches
│   ├── host/                     files and services (systemd, OpenRC) written by install commands
│   └── version/                  build version (set with -ldflags)
├── web/                          WebUI (TanStack Start), own package.json
├── scripts/
│   ├── ts/                       e2e test suite (Bun)
│   └── release/                  build, package, install scripts
├── tools/
│   ├── topology.json             the e2e topology, read by tools/ts and tools/tofu
│   ├── ts/                       Docker and Lima VM topologies; node setup and deploy on the AWS one (Bun)
│   └── tofu/aws/                 AWS resources of the e2e topology (OpenTofu)
├── docs/                         user documentation
├── buf.yaml, buf.gen.yaml        buf module config (module path: api)
├── sqlc.yaml
├── go.mod                        one Go module for everything
├── plan.md                       target architecture
├── layout.md                     this file
└── CLAUDE.md                     rules for AI agents and humans
```

## Dependency rules

```
cmd/atellar ─► internal/cli ─► hub, manager, agent, dns, ingress      (roles)
                                   │
                                   ▼
            store, auth, pki, ipam, stream, events, network/*, host  (shared)
                                   │
                                   ▼
                                  api                                 (generated)

client ─► api        (client never imports internal/)
```

- Roles never import each other. Something two roles need moves down into a shared package.
- Shared packages never import roles or `cli`.
- `internal/network/*` is node-side code: imported by `agent`, `dns`, `ingress`. The Manager imports `network/policy` (the compiler is pure Go) and only wire constants from `network/datapath` (`DefaultDomain`) and `network/backbone` (ports, probe magic), so both sides of the protocol share one definition.
- `api/` imports nothing from this repo. `client/` imports only `api/`.
- No import cycles are "solved" with interfaces in a third package; move the code instead.

## Packages: when to create one

A new package needs at least one of these reasons; otherwise the code is a new file in an existing package:

1. **Shared**: two or more roles need it (`ipam`, `stream`, `auth`).
2. **A real boundary**: it wraps the kernel, a daemon or a database (`datapath`, `nft`, `runtime`, `postgres`), so the rest can be tested without it.
3. **Pure logic with its own invariants** that deserves table tests in isolation (`scheduler`, `topology`, `policy`).
4. **Size**: a package grows past roughly 5k lines and has a clean seam.

Never:

- `util`, `common`, `helpers`, `types`, `models`, `misc` packages.
- A package or interface per file, per struct or per "layer" (no domain/usecase/repository/port layering).
- An interface with one implementation, unless it is the test seam at a boundary from rule 2 (store, runtime, kernel ops). Define interfaces where they are consumed, keep them small.
- Wrappers that only forward calls.

## Files and naming

- One file per concept: a kind (`hub/deployments.go`), a controller (`controller/jobs.go`), a CLI noun (`cli/namespaces.go`). Tests sit next to the file (`jobs_test.go`).
- Package names: short, lowercase, one word, no stutter with exported names (`scheduler.Pick`, not `scheduler.SchedulerPick`).
- `xxxtest` packages (`storetest`, `pkitest`) hold fixtures and conformance suites shared by several packages' tests.

## Generated code

All generated code is committed, so `go build ./...` works with only Go installed. CI regenerates and fails on any diff.

| Source | Generator | Output |
|--------|-----------|--------|
| `api/atellar/v1/*.proto` | `buf generate` (protoc-gen-go, protoc-gen-connect-go, TypeScript for `web/`) | next to the protos (`paths=source_relative`), `web/src/gen/` |
| `bpf/*.c` | `go generate ./internal/network/datapath` (bpf2go via `go tool`) | `internal/network/datapath/*_bpfel.go` + `.o` |
| `internal/store/postgres/queries/*.sql` | `sqlc generate` | `internal/store/postgres/db/` |

Generator versions are pinned (`go.mod` `tool` directives, buf version in CI).

## Where new code goes

| Change | Files |
|--------|-------|
| New API kind | `api/atellar/v1/<kind>.proto` → `buf generate` → `internal/store` (interface, memory, postgres migration + queries, conformance cases) → `internal/hub/<kind>.go` (handlers + authz actions) → `internal/cli/<kind>.go` → `client/` if needed → `docs/` |
| New workload behavior | `internal/manager/controller/<kind>.go` (+ agent side in `internal/agent` if nodes act on it) |
| New data plane feature | `bpf/` + `internal/network/datapath` (maps, attach) + the agent code that fills the maps + datapath tests (`BPF_PROG_TEST_RUN`) + e2e check in `scripts/ts` |
| New system workload | `internal/<name>/` + subcommand in `internal/cli` + stream subscription in `internal/manager` |
| New CLI-only helper | the CLI file that uses it |

## Migration map

| Now | Target |
|-----|--------|
| `cmd/atellar/internal/cli` | `internal/cli` |
| `cmd/atellar/internal/server`, `pkg/apiserver/**` | `internal/hub` (handlers) and `internal/manager` (cluster logic) |
| `cmd/atellar/internal/agent`, `cmd/atellar/internal/workload`, `pkg/node/hardware` | `internal/agent` |
| `cmd/atellar/internal/host` | `internal/host` |
| `pkg/api`, `pkg/api/watch`, `pkg/apis/core/v1` | `api/atellar/v1` (protobuf) + `internal/stream` |
| `pkg/transport/**` | removed; Connect/gRPC handlers generated from `api/` |
| `pkg/auth/{authn,authz,token}` | `internal/auth` (one package) |
| `pkg/config/serverconfig`, `agentconfig`, `ctlconfig` | config file in the owning role (`hub`, `manager`, `agent`, `cli`) |
| `pkg/client`, `pkg/client/informer` | `client/` (watch helpers inside, informer only if a consumer needs it) |
| `pkg/controller/nodelifecycle` | `internal/manager/controller` |
| `pkg/scheduler` | `internal/manager/scheduler` |
| `pkg/network/ipam` | `internal/ipam` |
| `pkg/network/netns` | `internal/network/endpoint` |
| `pkg/network/overlay` (VXLAN) | removed; replaced by `internal/network/{datapath,backbone}` |
| `pkg/runtime/containerd` | `internal/agent/runtime` |
| `pkg/storage/**` | `internal/store/**` |
| `pkg/pki`, `pkg/events`, `pkg/version` | `internal/pki`, `internal/events`, `internal/version` |
