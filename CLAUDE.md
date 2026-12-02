# Atellar rules

## Sources of truth

- `plan.md`: the target architecture. `layout.md`: where code lives, package rules, where new code goes. Read both before larger changes.
- The current code is only a reference for the plan: no backward compatibility, change or remove it freely.
- Edit CLAUDE.md only when the user clearly asks.

## Approach

- Do not implement the user's words literally. Understand the goal behind a request and apply the most optimal, professional method that achieves it; push back when the request itself is flawed. If no sound method exists, do not implement it and explain why.

## Code

- Go first. Reach the best result with the least code. Reuse code that already exists in the project (and the allowed libraries in `plan.md`) instead of writing new code.
- Simple code where the problem is simple; complex code only where the problem is complex, with a short comment saying why.
- No slop: no dead code, no unused parameters or options, no speculative abstractions or "for later" hooks, no wrappers that only forward calls, no comments that repeat the code, no copy-pasted blocks that should be one function.
- New packages, interfaces and files follow `layout.md` (when to split, dependency direction, naming). No `util`/`common`/`types` packages, no layering (domain/usecase/repository).
- One `atellar` binary and one CLI for every role (subcommands, wired in `internal/cli`, built from `cmd/atellar`).
- Docs and comments are English. No em-dashes.

## Changing existing code

A change is finished only when everything it touches is consistent again. When you change code (a function, type, package, file or behavior):

1. Fix the thing itself completely: name, body, signature, and location (move it to the package/file where `layout.md` says it belongs).
2. Follow its dependents (callers, implementations, tests, generated code, docs, CLI help) and its dependencies (what it calls or receives), and update every one that is now wrong, misnamed, misplaced or would break. Do this even when that code is outside the original task.
3. Repeat for each thing you changed in step 2, until a step changes nothing more.
4. No compatibility shims, deprecated aliases or old-and-new side by side; the old form is removed in the same change.
5. Stop when `go build ./...`, `go vet ./...` and the unit tests pass, generated code is up to date, and nothing references the old form (search for it).

Stay on the dependency chain: fix what the change connects to, not unrelated code you happen to notice (mention that to the user instead).

## Tests

- Every feature ships with tests; prefer table-driven tests.
- Before running e2e, the unit tests must pass 100%.
- The project must have a local test suite written in TypeScript with the Bun runtime: tests under `scripts/ts`, tools (like VM generation) under `tools/ts`.
- For VMs you can use lima/limactl.
- Test topology (not limited to a fixed VM count, keep RAM usage low):
  - Build one `atellar-template` Alpine VM with every required package (Go, Docker, WireGuard tools, clang/llvm, nftables, ...) and clone every other VM from it instead of downloading again.
  - 1 system VM: runs the Hub and one Manager per cluster as Docker containers (Docker only for fast testing; in production they run as service processes). No agent runs here.
  - 3 clusters x 2 worker VMs = 6 workers. Workers run `atellar-agent` as a service.
  - Underlay networks (segments) are independent of clusters and must be discovered, not configured: e.g. one cluster's workers on two different segments, and one segment shared by workers of two clusters. Segments cannot reach each other. All VMs also share one "public" network (every node's public IP) used for WireGuard and Manager/Hub access, so cross-segment traffic goes over WireGuard. Include at least one worker with no private underlay at all, and at least two workers with no public IP (behind NAT) in different segments, so direct, hole-punched and relayed WireGuard paths are all exercised.
  - Bring everything up, admit workers into their clusters, connect Managers to the Hub, then run the checks.
