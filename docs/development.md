# Development

Where code lives and where new code goes is in [layout.md](../layout.md); the target design is in
[plan.md](../plan.md).

## Build

```bash
cargo build -p atellar-cli                    # target/debug/atellar
docker build -t atellar .                     # the release image, built from source
docker build --target binary -o dist .        # only the static binary, into dist/
```

A build on Linux needs:

- `rustup`; the versions are pinned in `rust-toolchain.toml`, and in
  `crates/datapath-ebpf/rust-toolchain.toml` for the eBPF programs (`rustup toolchain install` in both
  directories)
- `protoc` with its standard protos (`protobuf-compiler` and `libprotobuf-dev` on Debian and Ubuntu)
- `bpf-linker`, installed by `sudo scripts/bpf-linker.sh`
- a C compiler, which the crypto library needs

Nothing generated is committed: the build generates the API from `api/atellar/v1/*.proto`, and builds
and embeds the eBPF programs. On macOS only the operator commands are built, which need `rustup` and
`protoc`.

## Tests

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

PostgreSQL tests run when `ATELLAR_TEST_DATABASE_URL` points at a database they may create schemas in:

```bash
ATELLAR_TEST_DATABASE_URL=postgres://postgres:postgres@localhost:5432/atellar_test cargo test --workspace
```

Tests of the datapath, nftables, container networking, backbone and containerd need root and the kernel
modules `vrf` and `wireguard`, so they are ignored by default. Run them on a machine or VM made for it:

```bash
CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER='sudo -E' cargo test -p atellar-nft -- --ignored --test-threads=1
```

CI runs them on the runner's kernel and on Linux 5.10 (`.github/vm`). eBPF programs are tested through
`BPF_PROG_TEST_RUN`.

## End-to-end tests

`crates/e2e` builds the topology of `tools/topology.json` and runs the checks on it: 3 clusters of 2
workers, segments that are independent of clusters, NATed workers and relays, so that underlay, direct,
hole punched and relayed paths all carry traffic. Run the unit tests first.

```bash
cargo build -p atellar-cli -p atellar-e2e
target/debug/atellar-e2e local up --binary target/debug/atellar   # in Docker
target/debug/atellar-e2e local test
target/debug/atellar-e2e local down
```

`lima` in place of `local` uses VMs with one kernel per node, `aws` spot instances that OpenTofu
creates. Both have more steps; these, the node table, NAT modes and cost are in
[crates/e2e/README.md](../crates/e2e/README.md).

## Release

release-please keeps a pull request with the next version and the changelog, made from the commit
messages (`feat:`, `fix:`, `feat!:`). Merging it runs `.github/workflows/release.yml`: it tags the
commit, tests it, builds the packages of Linux and macOS on amd64 and arm64
(`scripts/release/package.sh`), pushes the image `ghcr.io/hasirciogluhq/atellar:<tag>`, and publishes
the release with checksums, SBOMs, a signature and the install scripts. Then it writes the formula
(`scripts/release/formula.sh`) to the Homebrew tap `hasirciogluhq/homebrew-tap`, with the tap's deploy
key from the secret `HOMEBREW_TAP_DEPLOY_KEY`. When a job fails, rerun it: the release stays a draft
until everything it needs is in place.
