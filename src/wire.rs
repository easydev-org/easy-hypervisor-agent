//! The reverse channel: the guest DIALS OUT to the daemon and serves protocol v2 over that TCP
//! connection, reconnecting forever.
//!
//! Nothing in the guest listens, so no process inside the guest can reach `exec`; nothing on any
//! network can connect in; and no NAT rule/DNAT/hostfwd is needed — the outbound connection the guest
//! opens is the one path NAT already carries. TCP is everywhere, so this file has no build tags.

use std::io;
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use crate::{proto::pb, serve, VERSION};

const PROTO_NAME: &str = "easy-hypervisor-agent";
const PROTO_VERSION: u32 = 2;

/// Dial `addr` and serve, reconnecting forever. Returns only on an unrecoverable configuration error.
pub fn run_reverse_connect(addr: &str, token: &str) -> Result<(), String> {
    // A bad address is a configuration error: fail loudly once, do not retry forever.
    if !addr.contains(':') {
        return Err(format!("-connect needs host:port, got {addr:?}"));
    }
    // Resolve once up front so a malformed host fails immediately rather than in the retry loop.
    if addr.to_socket_addrs().is_err() {
        return Err(format!("-connect {addr:?}: cannot resolve host:port"));
    }

    let mut backoff = Duration::from_secs(1);
    loop {
        match TcpStream::connect(addr) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                backoff = Duration::from_secs(1);
                eprintln!("{PROTO_NAME} {VERSION} connected out to {addr} (reverse channel, protocol v{PROTO_VERSION})");
                // Serve until the connection ends; on return, dial again.
                if let Err(e) = serve::serve_stream(&stream, token) {
                    if e.kind() != io::ErrorKind::UnexpectedEof {
                        eprintln!("connect: session on {addr} ended: {e} (reconnecting)");
                    }
                }
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
            Err(e) => {
                eprintln!("connect: dialing {addr}: {e} (retrying in {:?})", backoff);
                std::thread::sleep(backoff);
                if backoff < Duration::from_secs(30) {
                    backoff *= 2;
                }
                continue;
            }
        }
        std::thread::sleep(backoff);
    }
}
