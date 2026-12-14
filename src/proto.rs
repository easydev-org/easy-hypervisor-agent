//! Generated protobuf types for the agent protocol, plus the `prost::Message` re-export.

#![allow(clippy::all)]

pub mod pb {
    include!(concat!(env!("OUT_DIR"), "/easyvm.agent.v2.rs"));
}

pub use prost::Message;
