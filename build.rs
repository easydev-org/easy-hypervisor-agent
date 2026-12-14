//! Build the agent protocol types.
//!
//! The generated Rust source is COMMITTED at `src/proto_gen.rs` and `src/proto.rs` includes it directly,
//! so a normal build needs NO `protoc` on PATH — the same reason the Go agent commits its `.pb.go`.
//!
//! When `protoc` IS available (developer hosts, the linux/win/mac CI jobs), we regenerate
//! `src/proto_gen.rs` from `proto/agent.proto` so a .proto edit is picked up automatically. The QEMU-VM
//! jobs (BSD/Solaris/illumos/Haiku/Hurd/DragonFly/Redox) build with the committed file and never need
//! protoc at all.

use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=proto/agent.proto");
    println!("cargo:rerun-if-changed=src/proto_gen.rs");

    let have_protoc = std::process::Command::new("protoc")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    if have_protoc {
        let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR");
        prost_build::Config::new()
            .out_dir(Path::new(&out_dir))
            .compile_protos(&["proto/agent.proto"], &["proto"])
            .expect("compile agent.proto");
        let gen = Path::new(&out_dir).join("easyvm.agent.v2.rs");
        if let Ok(bytes) = std::fs::read(&gen) {
            // Refresh the committed copy so protoc-less builds get identical types.
            let _ = std::fs::write("src/proto_gen.rs", bytes);
        }
    }
    // Without protoc, `src/proto.rs` includes the committed `src/proto_gen.rs` directly.
}
