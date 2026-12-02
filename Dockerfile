# syntax=docker/dockerfile:1
#
# The atellar image: one binary for every role. The Hub and Managers run it
# in the local test suite; nodes pull it to run the DNS and ingress system
# DaemonSets. The node stage is a test node for the local suite
# (tools/ts/local.ts): containerd, runc and the agent in one privileged
# container. Build from the repository root:
#   docker build -t atellar .
#   docker build --target node -t atellar-node .

FROM --platform=$BUILDPLATFORM golang:1.27-alpine AS build

WORKDIR /src
ENV CGO_ENABLED=0

COPY go.mod go.sum ./
RUN --mount=type=cache,target=/go/pkg/mod go mod download

COPY api/ ./api/
COPY client/ ./client/
COPY cmd/ ./cmd/
COPY internal/ ./internal/

ARG VERSION=dev
ARG TARGETOS TARGETARCH
RUN --mount=type=cache,target=/go/pkg/mod \
    --mount=type=cache,target=/root/.cache/go-build \
    GOOS=$TARGETOS GOARCH=$TARGETARCH go build -trimpath \
      -ldflags="-s -w -X github.com/hasirciogluhq/atellar/internal/version.Version=${VERSION}" \
      -o /out/atellar ./cmd/atellar

FROM alpine:3.22 AS node

# ctr imports the system image and runs test commands; iproute2, nftables
# and wireguard-tools are for debugging only: the agent uses netlink.
RUN apk add --no-cache ca-certificates containerd containerd-ctr runc iproute2 nftables wireguard-tools
COPY --from=build /out/atellar /usr/local/bin/atellar
COPY scripts/node-entrypoint.sh /usr/local/bin/node-entrypoint
ENTRYPOINT ["/usr/local/bin/node-entrypoint"]

FROM alpine:3.22

RUN apk add --no-cache ca-certificates

COPY --from=build /out/atellar /usr/local/bin/atellar

ENTRYPOINT ["/usr/local/bin/atellar"]
