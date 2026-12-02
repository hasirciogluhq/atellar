# syntax=docker/dockerfile:1
#
# The atellar image: one binary for every role. The Hub and Managers run it
# in the local test suite; nodes pull it to run the DNS and ingress system
# DaemonSets. Build from the repository root:
#   docker build -t atellar .

FROM golang:1.27-alpine AS build

WORKDIR /src
ENV CGO_ENABLED=0

COPY go.mod go.sum ./
RUN --mount=type=cache,target=/go/pkg/mod go mod download

COPY api/ ./api/
COPY cmd/ ./cmd/
COPY internal/ ./internal/

ARG VERSION=dev
RUN --mount=type=cache,target=/go/pkg/mod \
    --mount=type=cache,target=/root/.cache/go-build \
    go build -trimpath \
      -ldflags="-s -w -X github.com/hasirciogluhq/atellar/internal/version.Version=${VERSION}" \
      -o /out/atellar ./cmd/atellar

FROM alpine:3.22

RUN apk add --no-cache ca-certificates

COPY --from=build /out/atellar /usr/local/bin/atellar

ENTRYPOINT ["/usr/local/bin/atellar"]
