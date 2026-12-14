//! Compile the agent protocol (proto/agent.proto) into Rust types with prost.
//!
//! The .proto is kept byte-identical to easy-hypervisor's host-side copy
//! (crates/easy-hypervisor-vmm/proto/agent.proto), so the wire matches exactly.

fn main() {
    println!("cargo:rerun-if-changed=proto/agent.proto");
    prost_build::Config::new()
        .compile_protos(&["proto/agent.proto"], &["proto"])
        .expect("compile agent.proto");
}
