# Development VM

For machines whose own kernel lacks VRF, WireGuard or dummy devices, where neither Docker nor kind
can run the agent's data plane. A QEMU VM with Ubuntu's 6.8 kernel, Docker and containerd; it uses KVM
when there is one and software emulation, about 10 times slower, when not. Needs Docker, QEMU
(`qemu-system-x86`, `qemu-utils`), `socat` and `e2fsprogs` on the host.

```sh
tools/vm/vm.sh build                  # once, about 2 minutes
tools/vm/vm.sh up 2331                # /tmp/vm/share on the host is /host in the VM
T=600 tools/vm/vm.sh run 2331 'uname -r'
tools/vm/vm.sh down 2331
```

Root-only tests: `cargo test -p <crate> --no-run` prints the test binary; copy it to the share and run
it with `--ignored --test-threads=1`. The VM has no internet. Its glibc is that of Ubuntu 24.04. The runtime tests
need an image, see `.github/vm`, which boots Linux 5.10 as a `cargo test` runner in CI and works
without KVM too.

The whole e2e topology runs in one VM with 6000 MiB:

```sh
cargo build --release -p atellar-cli -p atellar-e2e
tools/vm/e2e.sh images && tools/vm/e2e.sh vm
tools/vm/e2e.sh build --binary target/release/atellar
tools/vm/e2e.sh run up --no-build && tools/vm/e2e.sh run test
```

Without KVM set `FACTOR=8` (the default) and expect the managers to lose their lease when the disk is
slow. Where ghcr.io image downloads are blocked, build Pebble 2.10.3 from its Go module
(`go install github.com/letsencrypt/pebble/v2/cmd/pebble@v2.10.3`) and tag an image
with the same name that also has the module's `test` directory as `/test`.
