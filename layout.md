# Atellar code layout

`plan.md` says what Atellar is. This file says where its code lives, how crates depend on each other, and where new code goes.

## Tree

```
atellar/
├── Cargo.toml                    workspace: members, shared dependency versions, the one version of Atellar
├── api/                          crate atellar-api: the protobuf API, generated at build time (needs protoc)
│   └── atellar/v1/               package atellar.v1: one .proto per kind
├── crates/
│   ├── cli/                      the `atellar` binary: clap tree, one file per noun, CLI contexts
│   ├── client/                   client of the API for the CLI, tests and tools
│   ├── operator/                 SDK for operators: programs that keep custom objects running
│   ├── hub/                      Hub process: handlers (one file per kind), placement, namespace and IP block
│   │                             allocation, Manager streams, audit log
│   ├── manager/                  Manager process: controllers (one file each), agent and workload streams,
│   │                             leader lease, path pushes
│   ├── agent/                    Agent process: Manager stream, reconcile, container lifecycle, probes, logs, the lease
│   │                             that fences the node, network watcher
│   ├── dns/                      namespace-aware DNS server
│   ├── ingress/                  edge proxy, ACME, L4 listeners
│   ├── store/                    storage trait, memory and PostgreSQL implementations, conformance suite
│   │   └── migrations/           SQL migrations, embedded in the binary
│   ├── auth/                     credentials, principals, actions and scopes, authentication of calls
│   ├── pki/                      CA, certificates, CA pinning, TLS configurations
│   ├── stream/                   snapshot and delta protocol of all bidirectional streams, reconnecting
│   ├── events/                   in-process broker that feeds watches
│   ├── ipam/                     address blocks and allocations with cooldown (pure)
│   ├── cron/                     cron schedules (pure)
│   ├── scheduler/                node selection (pure)
│   ├── topology/                 segments, path choice per node pair, relay assignment (pure)
│   ├── policy/                   NetworkPolicy compiler to per-node rule sets (pure)
│   ├── runtime/                  containerd client, runc and runsc runtime classes
│   ├── datapath-ebpf/            the eBPF programs (own workspace, nightly toolchain, target bpfel-unknown-none)
│   ├── datapath-abi/             map layouts and constants shared by the programs and the loader (no_std)
│   ├── datapath/                 loader, pinned maps, attachment, flow records
│   ├── nft/                      the one Atellar nftables table: zones, NAT, service fallback, grants, policy sets
│   ├── endpoint/                 container veth, addresses, routes, neighbors, VRF devices, sysctls
│   ├── backbone/                 WireGuard, backbone routes, probing, hole punching, relay forwarder
│   ├── origin/                   ingress tunnel: listener (agent side) and dialer (ingress side)
│   ├── host/                     what Atellar puts on a machine: services (systemd, OpenRC), private files
│   └── e2e/                      end-to-end topology on Docker or VMs and the suite that runs on it
├── scripts/
│   ├── bpf-linker.sh             installs the pinned eBPF linker
│   ├── node-entrypoint.sh        entry point of the test node image
│   └── release/                  package, install and uninstall scripts
├── .github/
│   ├── workflows/                tests and releases
│   ├── actions/rust/             the build environment of the workflows
│   └── vm/                       the VM that runs privileged tests on Linux 5.10
├── Dockerfile                    the release image, the test node image and builds from source
├── tools/
│   ├── vm/                       a VM with the needed kernel for development machines without one
│   ├── topology.json             the e2e topology, read by crates/e2e and tools/tofu
│   └── tofu/aws/                 AWS resources of the e2e topology (OpenTofu)
├── docs/                         user documentation
├── deny.toml                     allowed licences and sources of dependencies
├── release-please-config.json    what a release changes
├── plan.md                       target architecture
├── layout.md                     this file
└── CLAUDE.md                     rules for AI agents and humans
```

A crate's directory is its name without the `atellar-` prefix.

## Dependency rules

```
cli ─► hub, manager, agent, dns, ingress          (roles: only cli depends on them, they never depend on each other)
             │
             ▼
   store, auth, pki, stream, network and pure crates    (shared)
             │
             ▼
            api
```

- Pure crates (ipam, cron, scheduler, topology, policy) do no I/O and take the time as an argument.
- `client` depends on api, auth and pki only, `operator` on client, events and stream.
- A role reaches another role only over the API.

## Where new code goes

- A new API kind: a `.proto` in `api/atellar/v1`, a line in `kinds!` (`crates/store/src/kind.rs`), a migration, a file in `crates/hub`, a file in `crates/cli`, documentation.
- A new controller: a file in `crates/manager/src/controller`.
- A new map or a changed layout: `datapath-abi`, and bump its `MAPS_VERSION`.
- Split a crate only for a different consumer, toolchain or privilege, or to keep pure logic testable alone. Split a file when it holds two subjects.

## Conventions

- Names say what a thing is in its crate: `store::Error`, not `store::StoreError`. No `util`, `common` or `types`.
- Errors: a `thiserror` enum where callers branch on the error, `anyhow` elsewhere. Handlers return `connectrpc::ConnectError`.
- Async is tokio. Tasks are owned: a `JoinSet`, `AbortOnDropHandle` or `CancellationToken` ends them with their owner; no detached task outlives it.
- Linux only code is `#[cfg(target_os = "linux")]`; the CLI's operator commands also build on macOS.
- Dependency versions live in the root `Cargo.toml`.
- Unit tests sit next to the code. Tests that need root, network namespaces or a kernel feature are `#[ignore = "needs root"]` and run with `--ignored` in a VM; PostgreSQL tests run when `ATELLAR_TEST_DATABASE_URL` is set.
