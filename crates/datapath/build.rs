//! Builds the eBPF programs with their own toolchain and linker, pinned and
//! documented in crates/datapath-ebpf/rust-toolchain.toml.

use anyhow::Context as _;
use aya_build::{Package, Toolchain};

const PROGRAMS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../datapath-ebpf");
const TOOLCHAIN: &str = include_str!("../datapath-ebpf/rust-toolchain.toml");

fn main() -> anyhow::Result<()> {
    let channel = TOOLCHAIN
        .lines()
        .find_map(|line| line.strip_prefix("channel = \"")?.strip_suffix('"'))
        .context("no channel in rust-toolchain.toml")?;
    // aya-build only watches the package itself, and builds in the current
    // directory, but the programs are a workspace of their own.
    println!("cargo::rerun-if-changed=../datapath-abi");
    std::env::set_current_dir(PROGRAMS)?;
    aya_build::build_ebpf(
        [Package { name: "atellar-datapath-ebpf", root_dir: PROGRAMS, ..Default::default() }],
        Toolchain::Custom(channel),
    )
}
