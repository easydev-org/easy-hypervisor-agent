//! easy-hypervisor-agent — the in-guest control channel for easy-hypervisor.
//!
//! ONE process, ONE mode: at boot it DIALS OUT to the daemon and serves protocol v2 (a varint
//! length-prefixed protobuf `Frame`) over that single TCP connection, reconnecting forever. It never
//! listens, so nothing inside or outside the guest can reach `exec`; the connection the guest opens is
//! the one outbound path NAT already carries.
//!
//! REST-semantics (exec / GET file / PUT file / GET files / DELETE file / stat), protobuf encoding,
//! `id`-multiplexed concurrency over one connection. The implementation lives in the library crate; this
//! binary only parses arguments and starts the reverse channel.

use std::env;

use easy_hypervisor_agent::{platform, wire, VERSION};

fn main() {
    let mut connect = env::var("AGENT_CONNECT").unwrap_or_default();
    let mut token = env::var("AGENT_TOKEN").unwrap_or_default();

    let mut args = env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-connect" | "--connect" => connect = args.next().unwrap_or_default(),
            "-token" | "--token" => token = args.next().unwrap_or_default(),
            "-h" | "--help" => {
                eprintln!(
                    "easy-hypervisor-agent {VERSION}\n\n  \
                     -connect host:port   dial the daemon's bridge listener (required)\n  \
                     -token   secret       shared secret sent in every frame's `auth`"
                );
                return;
            }
            other => {
                eprintln!("easy-hypervisor-agent: unknown argument {other:?}");
                std::process::exit(2);
            }
        }
    }

    if cfg!(unix) && !platform::is_root() {
        eprintln!("WARNING: not running as root; mount/mkfs/chroot against the target will fail");
    }
    if connect.is_empty() {
        eprintln!(
            "easy-hypervisor-agent {VERSION}: -connect host:port is required (reverse channel only; \
             there is no listening mode)"
        );
        std::process::exit(2);
    }

    if let Err(e) = wire::run_reverse_connect(&connect, &token) {
        eprintln!("connect: {e}");
        std::process::exit(1);
    }
}
