#!/usr/bin/env python3
"""Build the agent natively inside a real VM on a GitHub-hosted runner, WITHOUT anyvm/vmactions.

We reuse only the publicly-published guest images and SSH keys from the `anyvm-org/<os>-builder`
GitHub releases (the same images vmactions boots), and drive QEMU + SSH ourselves:

  1. resolve the newest `<os>-<release>.qcow2.zst` + `<os>-<release>-host.id_rsa` asset from the
     builder's releases;
  2. decompress the qcow2, copy it (so the image stays pristine), boot it under `qemu-system-x86_64`
     with `-accel kvm` (GitHub-hosted runners expose /dev/kvm) and a user-net hostfwd of :22;
  3. wait for SSH (root, key auth), copy the repo in with tar-over-ssh, `cargo build --release`;
  4. copy the binary back out.

No third-party action, no node, no anyvm.py: just python3 + qemu + ssh, all standard on the runner.
"""

import argparse
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request

API = "https://api.github.com/repos/anyvm-org/{os}-builder/releases/latest"
UA = {"User-Agent": "easy-hypervisor-agent-ci", "Accept": "application/vnd.github+json"}


def gh_get(url):
    req = urllib.request.Request(url, headers=UA)
    tok = os.environ.get("GITHUB_TOKEN")
    if tok:
        req.add_header("Authorization", "Bearer " + tok)
    with urllib.request.urlopen(req, timeout=60) as r:
        return r.read()


def list_assets(repo_os):
    url = API.format(os=repo_os)
    try:
        data = json.loads(gh_get(url))
    except Exception as e:
        sys.exit(f"cannot list releases for {repo_os}-builder: {e}")
    return {a["name"]: a["browser_download_url"] for a in data.get("assets", [])}


def pick_release(assets, prefix, preferred=None):
    """Return the assets.name key for `<prefix>-<release>` with no arch suffix (x86_64 images have no
    arch in the name). Optionally honour an explicit --release."""
    names = [n for n in assets if n.startswith(prefix + "-") and n.endswith(".qcow2.zst")]
    if not names:
        sys.exit(f"no .qcow2.zst for prefix {prefix!r} in assets")
    if preferred:
        for n in names:
            if n == f"{prefix}-{preferred}.qcow2.zst":
                return n
    # Highest release wins (numeric-aware sort of the middle field).
    def key(n):
        mid = n[len(prefix) + 1 : -len(".qcow2.zst")]
        return [int(x) if x.isdigit() else 0 for x in mid.replace("r", "").replace("v", "").split(".")]
    return sorted(names, key=key)[-1]


def download(url, dest, retries=4):
    print(f"  GET {url}")
    last = None
    for attempt in range(1, retries + 1):
        req = urllib.request.Request(url, headers=UA)
        try:
            with urllib.request.urlopen(req, timeout=1800) as r, open(dest, "wb") as f:
                total = 0
                while True:
                    chunk = r.read(1 << 20)
                    if not chunk:
                        break
                    f.write(chunk)
                    total += len(chunk)
                # GitHub release assets advertise Content-Length; verify we got it all.
                expect = r.headers.get("Content-Length")
                if expect is not None and int(expect) != total:
                    raise IOError(f"short read: {total} of {expect} bytes")
                print(f"    ok {total} bytes")
                return
        except Exception as e:  # noqa: BLE001
            last = e
            print(f"    attempt {attempt}/{retries} failed: {e}")
            time.sleep(3 * attempt)
    raise IOError(f"download failed after {retries} tries: {last}")


def wait_port(port, deadline):
    while time.time() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=2):
                return True
        except OSError:
            time.sleep(2)
    return False


def _sq(s):
    return "'" + s.replace("'", "'\\''") + "'"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--os", required=True, help="builder os name, e.g. freebsd, omnios, solaris, haiku")
    ap.add_argument("--release", default=None, help="explicit release (default: newest)")
    ap.add_argument("--out", required=True, help="where to write the built binary")
    ap.add_argument("--artifact-name", default="easy-hypervisor-agent", help="binary name in the repo")
    ap.add_argument("--mem", default="3072")
    ap.add_argument("--cpus", default="4")
    ap.add_argument("--ssh-port", default="auto")
    ap.add_argument("--boot-timeout", type=int, default=600)
    ap.add_argument("--user", default=None, help="ssh user (default: root, or 'user' for haiku)")
    args = ap.parse_args()

    ssh_user = args.user or ("user" if args.os == "haiku" else "root")
    work = tempfile.mkdtemp(prefix=f"vm-{args.os}-")
    print(f"workdir {work}")

    assets = list_assets(args.os)
    qcow_name = pick_release(assets, f"{args.os}", args.release)
    base = qcow_name[: -len(".qcow2.zst")]
    key_name = base + "-host.id_rsa"
    prof_name = base + ".profile.json"
    if key_name not in assets:
        sys.exit(f"missing ssh key asset {key_name}")
    print(f"image {base}")

    qcow_zst = os.path.join(work, base + ".qcow2.zst")
    qcow = os.path.join(work, base + ".qcow2")
    key = os.path.join(work, "host.id_rsa")
    download(assets[qcow_name], qcow_zst)
    download(assets[key_name], key)
    os.chmod(key, 0o600)
    profile = {}
    if prof_name in assets:
        try:
            profile = json.loads(gh_get(assets[prof_name]))
        except Exception:
            profile = {}

    print("  decompressing qcow2 (zstd)")
    rzst = subprocess.run(["zstd", "-d", "-f", qcow_zst, "-o", qcow])
    if rzst.returncode != 0:
        sys.exit("zstd decompress failed")

    # Pick a free TCP port for the ssh hostfwd.
    def free_port():
        s = socket.socket()
        s.bind(("127.0.0.1", 0))
        p = s.getsockname()[1]
        s.close()
        return p

    ssport = args.ssh_port if args.ssh_port not in ("0", "auto") else free_port()
    ssport = int(ssport)

    # qemu args: default to a plain pc + virtio disk + user net with ssh hostfwd. Honour a few profile
    # fields (machine type / net card) so guests that need pc+e1000 vs virtio work.
    machine = profile.get("machine_type") or "pc"
    net_card = profile.get("net_card") or "virtio-net-pci"
    disk_if = profile.get("disk_if") or "virtio"
    ifname = "virtio-blk-pci" if disk_if == "virtio" else "ide-hd"
    drive = f"file={qcow},if=none,format=qcow2,id=hd0,cache=writeback"
    serial = os.path.join(work, "serial.log")
    qemu = [
        "qemu-system-x86_64",
        "-machine", machine,
        "-accel", "kvm",
        "-cpu", "max",
        "-smp", args.cpus,
        "-m", args.mem,
        "-nodefaults",
        "-drive", drive,
        "-device", f"{ifname},drive=hd0",
        "-netdev", f"user,id=n0,hostfwd=tcp:127.0.0.1:{ssport}-:22",
        "-device", f"{net_card},netdev=n0",
        "-device", "virtio-rng-pci",
        "-display", "none",
        "-serial", f"file:{serial}",
        "-monitor", "none",
    ]
    print("  qemu:", " ".join(qemu))
    proc = subprocess.Popen(qemu)

    def serial_tail(n=4000):
        try:
            return open(serial, errors="replace").read()[-n:]
        except OSError:
            return "(no serial)"

    ssh_base = [
        "ssh", "-i", key, "-p", str(ssport),
        "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null",
        "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes",
        "-o", "ConnectTimeout=10", "-o", "ServerAliveInterval=15",
    ]
    scp_base = [
        "scp", "-i", key, "-P", str(ssport),
        "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null",
        "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes",
    ]

    def run(cmd, **kw):
        print("  $", " ".join(cmd))
        return subprocess.run(cmd, **kw)

    try:
        # Wait for SSH to answer as the guest user.
        deadline = time.time() + args.boot_timeout
        print(f"  waiting for ssh on :{ssport} (up to {args.boot_timeout}s)")
        # Guard: if qemu dies (bad image/args), stop early instead of waiting the full timeout.
        waited = time.time()
        while time.time() < deadline:
            if proc.poll() is not None:
                print("  qemu exited early; serial tail:", serial_tail())
                sys.exit("qemu exited before ssh")
            if wait_port(ssport, min(deadline, time.time() + 5)):
                break
        if proc.poll() is not None:
            print("  qemu exited early; serial tail:", serial_tail())
            sys.exit("qemu exited before ssh")
        if not wait_port(ssport, deadline):
            print("  serial tail:")
            try:
                print(open(serial, errors="replace").read()[-3000:])
            except OSError:
                pass
            sys.exit("ssh port never opened")
        # The port may open before sshd is ready; retry an actual command.
        up = False
        while time.time() < deadline:
            r = run(ssh_base + [f"{ssh_user}@127.0.0.1", "true"], capture_output=True)
            if r.returncode == 0:
                up = True
                break
            time.sleep(5)
        if not up:
            print(open(serial, errors="replace").read()[-3000:])
            sys.exit("ssh never authenticated")

        # Prepare a build dir on the guest, stream the repo in via tar-over-ssh.
        run(ssh_base + [f"{ssh_user}@127.0.0.1",
                        "rm -rf /tmp/agent-src && mkdir -p /tmp/agent-src"], check=True)
        tar = subprocess.Popen(
            ["tar", "-C", os.getcwd(), "--exclude=./target", "--exclude=./.git", "-cf", "-", "."],
            stdout=subprocess.PIPE,
        )
        untar = subprocess.Popen(
            ssh_base + [f"{ssh_user}@127.0.0.1", "tar -C /tmp/agent-src -xf -"],
            stdin=tar.stdout,
        )
        tar.stdout.close()
        if untar.wait() != 0 or tar.wait() != 0:
            sys.exit("source sync failed")

        # Build inside the guest. Per-OS: (1) ensure a downloader, (2) try the OS's packaged rust,
        # (3) fall back to rustup. Errors are surfaced (not all silenced) so the log shows the real cause.
        # NOTE: a single unknown package name makes the whole pkg install abort, so only name packages
        # that exist on each OS (FreeBSD's `rust` already includes cargo).
        if args.os == "freebsd":
            prep = ("export ASSUME_ALWAYS_YES=yes; pkg bootstrap -f || true; pkg install -y rust curl")
        elif args.os == "netbsd":
            prep = ("export PKG_PATH=\"https://cdn.netbsd.org/pub/pkgsrc/packages/NetBSD/$(uname -p)/$(uname -r)/All\"; "
                    "pkg_add rust curl")
        elif args.os == "openbsd":
            prep = "pkg_add rust curl"
        elif args.os == "omnios":
            prep = "pkg install --accept rust curl"
        elif args.os == "solaris":
            prep = "pkg install --accept rust curl"
        elif args.os == "dragonflybsd":
            prep = "env ASSUME_ALWAYS_YES=yes pkg install -y rust curl"
        elif args.os == "haiku":
            prep = "pkgman install -y rust curl"
        elif args.os == "hurd":
            prep = "apt-get update && apt-get install -y cargo rustc curl gcc"
        elif args.os == "redox":
            prep = "true"
        else:
            prep = "true"

        # Universal rustup fallback: needs a downloader. Try curl, then wget, then FreeBSD fetch.
        rustup = (
            "command -v cargo >/dev/null 2>&1 || { "
            "if command -v curl >/dev/null 2>&1; then "
            "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs -o /tmp/rustup.sh; "
            "elif command -v wget >/dev/null 2>&1; then "
            "wget -O /tmp/rustup.sh https://sh.rustup.rs; "
            "elif command -v fetch >/dev/null 2>&1; then "
            "fetch -o /tmp/rustup.sh https://sh.rustup.rs; "
            "fi; "
            "[ -s /tmp/rustup.sh ] && sh /tmp/rustup.sh -y --profile minimal; "
            "}; "
            ". \"$HOME/.cargo/env\" 2>/dev/null || true; "
        )
        guest_script = (
            # prep + rustup are best-effort (a package may be missing but rustup still works, or vice
            # versa); the actual cargo build is what must succeed, so only it inherits strict failure.
            "PATH=/usr/local/bin:/usr/pkg/bin:/opt/local/bin:/usr/bin:/bin:/sbin:/usr/sbin:$PATH; "
            "export PATH; "
            "printf '=== prep ===\\n'; ( " + prep + " ) || printf 'prep step failed (continuing)\\n'; "
            "printf '=== rust ===\\n'; "
            + rustup +
            "command -v cargo || printf 'cargo NOT on PATH\\n'; "
            "cargo --version 2>&1 || true; "
            "cd /tmp/agent-src && cargo build --release && "
            "cp target/release/easy-hypervisor-agent /tmp/agent-built && "
            "file /tmp/agent-built"
        )
        build = run(ssh_base + [f"{ssh_user}@127.0.0.1", "sh -c " + _sq(guest_script)],
                    capture_output=True, text=True)
        print(build.stdout)
        print(build.stderr[-3000:])
        if build.returncode != 0:
            sys.exit("guest build failed")

        # Pull the binary back.
        r = run(scp_base + [f"{ssh_user}@127.0.0.1:/tmp/agent-built", args.out])
        if r.returncode != 0:
            sys.exit("scp back failed")
        print(f"OK built {args.out}")
    finally:
        try:
            run(ssh_base + [f"{ssh_user}@127.0.0.1", "poweroff"], capture_output=True)
        except Exception:
            pass
        time.sleep(2)
        proc.terminate()
        try:
            proc.wait(timeout=20)
        except subprocess.TimeoutExpired:
            proc.kill()


if __name__ == "__main__":
    main()
