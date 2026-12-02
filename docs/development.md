# Development

Where code lives and where new code goes is in [layout.md](../layout.md); the target design is in
[plan.md](../plan.md).

## Build

```bash
go build ./cmd/atellar
docker build -t atellar .                     # image of the DNS and ingress DaemonSets
```

Generated code is committed, so a build needs only Go. Release builds set the version with
`-ldflags "-X github.com/hasirciogluhq/atellar/internal/version.Version=v0.1.0"`.

## Unit tests

```bash
go test ./...
go vet ./...
```

PostgreSQL store tests run when `ATELLAR_TEST_DATABASE_URL` points at a database they may create
schemas in; otherwise they are skipped:

```bash
ATELLAR_TEST_DATABASE_URL='postgres://postgres:postgres@localhost:5432/atellar_test?sslmode=disable' go test ./...
```

Tests of the datapath, backbone, origin tunnel, DNS server and containerd runtime need Linux and
root and skip otherwise (`go test -exec sudo ./internal/...` on a Linux machine). eBPF programs are
tested without VMs through `BPF_PROG_TEST_RUN`.

## Generated code

| Source | Command | Output |
|--------|---------|--------|
| `api/atellar/v1/*.proto` | `buf generate` | `*.pb.go` and `atellarv1connect/` next to the protos |
| `internal/store/postgres/queries/*.sql`, `migrations/*.sql` | `go run github.com/sqlc-dev/sqlc/cmd/sqlc@v1.31.1 generate` | `internal/store/postgres/db/` |
| `bpf/*.c` | `go generate ./internal/network/datapath` (bpf2go, needs clang) | `internal/network/datapath/*_bpfel.go`, `*_bpfel.o` |

The protoc plugins and bpf2go are `tool` directives in `go.mod`. CI regenerates the protobuf and
sqlc code and fails on any diff.

## End-to-end tests

The e2e suite is TypeScript on Bun: the topology tools are in `tools/ts`, the checks in
`scripts/ts`. The topology has 3 clusters of 2 workers, segments that are independent of clusters,
NATed workers and relays, so underlay, direct, hole punched and relayed paths all carry traffic.
Run the unit tests first.

Local, with Docker:

```bash
bun tools/ts/local.ts up                 # images, Postgres, Pebble (ACME), Hub, 3 Managers, NATs, 6 workers
bun test scripts/ts/local.test.ts        # the checks
bun tools/ts/local.ts down
```

On AWS (spot instances, including a kernel 5.10 worker with `--min-kernel`):
`bun tools/ts/aws.ts up` and `bun tools/ts/aws.ts down`. Every command, the node table and the
cost are in [tools/ts/README.md](../tools/ts/README.md).

## Release

Pushing a `v*` tag runs `.github/workflows/release.yml`: `scripts/release/package.sh` builds
`atellar` for linux/amd64 and linux/arm64 into one tarball and the release gets it together with
`install.sh` and `uninstall.sh`.
