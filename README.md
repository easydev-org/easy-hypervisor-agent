# easy-hypervisor-agent

The in-guest control channel for [easy-hypervisor](https://github.com/easydev-org/easy-hypervisor).
One static Rust binary that the guest runs as root at boot; it DIALS OUT to the hypervisor and serves a
small request/reply protocol over that single TCP connection, so the hypervisor can run commands, read
and write files, and power the guest off — on a NAT-only pipeline where nothing can connect *into* the
guest.

This is a clean-room Rust rewrite of the Go `easyvm-agent`, wire-compatible with easy-hypervisor's host
side (`proto/agent.proto`).

## Design

- **Reverse channel only.** The guest dials the daemon (`-connect host:port`), never listens. The
  connection the guest opens is the one path NAT already carries; no hostfwd, no tap, no DNAT.
- **REST semantics, protobuf encoding.** Ops are resources+methods (`exec` ~ `POST /exec`,
  `file_get` ~ `GET /file`, `file_put` ~ `PUT /file`, `file_list` ~ `GET /files`,
  `file_delete` ~ `DELETE /file`, `file_stat` ~ `HEAD /file`), carried as a varint length-prefixed
  protobuf `Frame`.
- **`id`-multiplexed concurrency.** Every frame carries an `id`; one connection runs up to 64 requests
  in parallel on a worker pool, replies matched by `id`. A blocking `job{wait}` or a large streamed file
  never stalls a `ping`/`exec` on the same connection.
- **Raw bytes, no base64.** Streamed files move as `bytes data` chunks, so a 10 GiB file is many chunks,
  each its own frame — the guest holds one chunk in memory at any size.
- **Static, dependency-free.** `panic = "abort"`, LTO, stripped. No libc beyond the platform's.

## Ops (protocol v2)

`ping`, `info`, `exec`, `exec_status`, `job`, `kill`, `file_get`, `file_put`, `file_stat`,
`file_list`, `file_open`, `file_read`, `file_write_start`, `file_close`, `file_delete`, `shutdown`.

## Run (inside the guest)

```
AGENT_TOKEN=secret easy-hypervisor-agent -connect 10.0.2.2:47590
```

It must run as root (it exists to run `mount`/`mkfs`/`chroot`/`poweroff`). Install to start at boot:
- **Linux (systemd)**: see `init/easy-hypervisor-agent.service`.
- **FreeBSD / NetBSD (rc.d)**: see `init/easy_hypervisor_agent`.

## Build

Native: `cargo build --release`.

All targets: the `.github/workflows/build-agent.yml` matrix builds each OS in its own job with the full
toolchain-install flow:
- **cross from ubuntu** (tier-1, prebuilt std): `linux-musl`, `windows-gnu`;
- **native runners**: macOS, Windows;
- **QEMU VMs on the runner's own `/dev/kvm`** (`vmactions/*-vm`): FreeBSD, NetBSD, OpenBSD, Solaris 11.4,
  illumos (OmniOS), DragonFly, Haiku, GNU/Hurd, Redox.

Illumos is built on **OmniOS** (an illumos distribution; Rust target `x86_64-unknown-illumos`). Real
Solaris 11.4 is the separate `x86_64-pc-solaris` target.

## Protocol

The wire is a varint length prefix, then that many bytes of a serialized `Frame` (protobuf). The
`.proto` is byte-identical to easy-hypervisor's host-side copy.
