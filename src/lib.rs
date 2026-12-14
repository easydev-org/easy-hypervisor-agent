//! easy-hypervisor-agent library: the protocol, framing, server ops, and the reverse-channel driver.
//! The `easy-hypervisor-agent` binary is a thin wrapper over these.

pub mod frame;
pub mod platform;
pub mod proto;
pub mod serve;
pub mod server;
pub mod wire;

/// Agent version (from Cargo.toml), reported by `info`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
