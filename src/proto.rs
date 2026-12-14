//! Generated protobuf types for the agent protocol, plus the `prost::Message` re-export.
//!
//! The generated source is COMMITTED at `src/proto_gen.rs` (zig-style: no `protoc` needed to build, the
//! same reason the Go agent commits its `.pb.go`). `build.rs` refreshes that file from `proto/agent.proto`
//! when `protoc` is available during development; otherwise the committed copy is used as-is.

#![allow(clippy::all)]

pub mod pb {
    include!("proto_gen.rs");
}

pub use prost::Message;
