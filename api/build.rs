//! Generates messages, service traits and clients; needs `protoc` on the PATH.

fn main() -> std::io::Result<()> {
    let root = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let mut protos = Vec::new();
    for entry in std::fs::read_dir(root.join("atellar/v1"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "proto") {
            protos.push(path);
        }
    }
    protos.sort();
    println!("cargo:rerun-if-changed=atellar/v1");
    connectrpc_build::Config::new()
        .files(&protos)
        .includes(&[root])
        .include_file("_connectrpc.rs")
        .compile()
        .map_err(std::io::Error::other)
}
