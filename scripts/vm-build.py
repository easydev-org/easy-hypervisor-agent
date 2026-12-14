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
import shutil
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


def parse_size(s):
    """Parse '16G'/'512M'/'1024' into bytes."""
    s = str(s).strip().upper()
    mult = 1
    if s.endswith("G"):
        mult = 1 << 30
        s = s[:-1]
    elif s.endswith("M"):
        mult = 1 << 20
        s = s[:-1]
    elif s.endswith("K"):
        mult = 1 << 10
        s = s[:-1]
    try:
        return int(float(s) * mult)
    except ValueError:
        return 0


def decompress_with_retry(url, zst_path, out_path, attempts=3):
    """Decompress the .zst; if it's truncated, re-download and retry. GitHub release assets redirect to
    objects.githubusercontent.com and a connection can drop a few bytes short even when the byte count
    matches a partial header — so we verify by actually decompressing."""
    for k in range(1, attempts + 1):
        if not os.path.exists(zst_path):
            download(url, zst_path)
        r = subprocess.run(["zstd", "-d", "-f", zst_path, "-o", out_path])
        if r.returncode == 0:
            return True
        print(f"    zstd failed (attempt {k}/{attempts}); re-downloading")
        try:
            os.remove(zst_path)
        except OSError:
            pass
        download(url, zst_path)
    return False


def _sq(s):
    return "'" + s.replace("'", "'\\''") + "'"


def _find_firmware():
    """Locate an x86_64 UEFI CODE firmware (edk2/OVMF) on the host. Returns (code, vars_template) or
    (None, None). FreeBSD/NetBSD/OpenBSD pc images are built for UEFI and will not boot on SeaBIOS."""
    code_candidates = [
        "/usr/share/OVMF/OVMF_CODE_4M.fd",
        "/usr/share/OVMF/OVMF_CODE.fd",
        "/usr/share/ovmf/OVMF.fd",
        "/usr/share/edk2/x64/OVMF_CODE.fd",
        "/usr/share/edk2/ovmf/OVMF_CODE.fd",
        "/usr/share/qemu/edk2-x86_64-code.fd",
        "/opt/qemu-virgl/share/qemu/edk2-x86_64-code.fd",
    ]
    vars_candidates = [
        "/usr/share/OVMF/OVMF_VARS_4M.fd",
        "/usr/share/OVMF/OVMF_VARS.fd",
        "/usr/share/edk2/x86_64/OVMF_VARS.fd",
        "/usr/share/qemu/edk2-x86_64-vars.fd",
        "/opt/qemu-virgl/share/qemu/edk2-x86_64-vars.fd",
    ]
    code = next((p for p in code_candidates if os.path.exists(p)), None)
    vars_t = next((p for p in vars_candidates if os.path.exists(p)), None)
    return code, vars_t


def rewrite_qemu_spec(raw, qemu_bin, disk, ssport, serial, work, vars_path, smp=None, mem=None):
    """Take anyvm's exact qemu arg list for an OS and rewrite only the per-run paths/ports."""
    code_fw, vars_fw = _find_firmware()
    out = [qemu_bin]
    i = 1
    n = len(raw)
    while i < n:
        a = raw[i]
        nxt = raw[i + 1] if i + 1 < n else None
        if a == "-smp" and smp is not None:
            out.extend(["-smp", str(smp)])
            i += 2
            continue
        if a == "-m" and mem is not None:
            out.extend(["-m", str(mem)])
            i += 2
            continue
        if a == "-chardev":
            # serial chardev entry: drop it entirely; we add a plain -serial file: below.
            i += 2
            continue
        if a == "-serial":
            out.extend(["-serial", f"file:{serial}"])
            i += 2
            continue
        if a == "-netdev":
            # keep the subnet/NIC expectations but repoint the ssh hostfwd to our chosen localhost port.
            v = nxt
            # preserve the guest port the spec targets (22 normally, 23 for redox's telnet)
            guest_port = "22"
            for p in v.split(","):
                if p.startswith("hostfwd=") and "-:" in p:
                    guest_port = p.rsplit("-:", 1)[1]
                    break
            parts = [p for p in v.split(",") if not p.startswith("hostfwd=")]
            parts.append(f"hostfwd=tcp:127.0.0.1:{ssport}-:{guest_port}")
            out.extend(["-netdev", ",".join(parts)])
            i += 2
            continue
        if a == "-drive":
            v = nxt
            if "if=pflash" in v:
                # UEFI pflash: rewrite to the runner's firmware; the writable one gets our vars copy.
                if "readonly=on" in v or "readonly" in v:
                    if code_fw:
                        out.extend(["-drive", f"if=pflash,format=raw,readonly=on,file={code_fw}"])
                    # if no fw, drop (falls back to BIOS)
                else:
                    if vars_fw:
                        import shutil as _sh
                        try:
                            _sh.copyfile(vars_fw, vars_path)
                            out.extend(["-drive", f"if=pflash,format=raw,file={vars_path}"])
                        except OSError:
                            pass
                i += 2
                continue
            # disk drive: rewrite the file= to our qcow, keep if=/discard/etc.
            segs = [s for s in v.split(",") if not s.startswith("file=")]
            out.extend(["-drive", f"file={disk}," + ",".join(segs)])
            i += 2
            continue
        if a == "-display":
            out.extend(["-display", "none"])
            i += 2
            continue
        if a == "-monitor":
            out.extend(["-monitor", "none"])
            i += 2
            continue
        if a in ("-vga",):
            # graphics are off with -display none; keep the arg harmless by dropping it
            i += 2
            continue
        out.append(a)
        i += 1
    return out


def fallback_qemu(qemu_bin, disk, ssport, serial, cpus, mem):
    """Minimal command if no captured spec exists (should not happen for our OS set)."""
    code_fw, vars_fw = _find_firmware()
    cmd = [
        qemu_bin, "-machine", "pc,accel=kvm", "-cpu", "host", "-smp", str(cpus), "-m", str(mem),
        "-drive", f"file={disk},format=qcow2,if=virtio,discard=unmap",
        "-rtc", "base=utc,clock=host,driftfix=slew",
        "-netdev", f"user,id=net0,hostfwd=tcp:127.0.0.1:{ssport}-:22",
        "-device", "e1000,netdev=net0",
        "-display", "none", "-serial", f"file:{serial}", "-monitor", "none",
    ]
    return cmd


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
    ap.add_argument("--disk-grow", default="16G", help="grow the qcow2 to this size (needs room for rust ~2GiB)")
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
    if not decompress_with_retry(assets[qcow_name], qcow_zst, qcow):
        sys.exit("zstd decompress failed after retries (download truncated)")

    # The image's virtual size is already large (FreeBSD's is ~205 GiB), so there is nothing to grow for
    # rust. Only grow a genuinely small image; never shrink.
    if args.disk_grow:
        try:
            cur = subprocess.run(["qemu-img", "info", "-f", "qcow2", "--output=json", qcow],
                                 capture_output=True, text=True)
            cur_bytes = json.loads(cur.stdout).get("virtual-size", 0) if cur.returncode == 0 else 0
        except Exception:
            cur_bytes = 0
        want = parse_size(args.disk_grow)
        if cur_bytes and want and want > cur_bytes:
            subprocess.run(["qemu-img", "resize", qcow, args.disk_grow], check=False)
            print(f"  grew disk {cur_bytes} -> {args.disk_grow}")
        else:
            print(f"  disk already {cur_bytes} bytes (>= {args.disk_grow}); no grow needed")

    # Pick a free TCP port for the ssh hostfwd.
    def free_port():
        s = socket.socket()
        s.bind(("127.0.0.1", 0))
        p = s.getsockname()[1]
        s.close()
        return p

    ssport = args.ssh_port if args.ssh_port not in ("0", "auto") else free_port()
    ssport = int(ssport)
    serial = os.path.join(work, "serial.log")

    # Build the qemu command from the EXACT spec anyvm uses for this OS (scripts/qemu-specs/<os>.json,
    # captured via `anyvm.py --dry-run`). We only rewrite the pieces that must change per run: the qemu
    # binary, the disk path, the ssh hostfwd port, the serial log path, the monitor and display, and the
    # UEFI firmware paths (resolved to the runner's edk2). Everything else (machine opts, cpu model, net
    # card, rtc, vga, rng) is kept verbatim — a wrong net subnet or NIC model is exactly what stopped
    # sshd from being reachable.
    spec_path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "qemu-specs", f"{args.os}.json")
    qemu_bin = shutil.which("qemu-system-x86_64") or "qemu-system-x86_64"
    vars_path = os.path.join(work, "efi-vars.fd")
    if os.path.exists(spec_path):
        raw = json.load(open(spec_path))["qemu"]
        qemu = rewrite_qemu_spec(raw, qemu_bin, qcow, ssport, serial, work, vars_path,
                                  smp=int(args.cpus), mem=int(args.mem))
    else:
        qemu = fallback_qemu(qemu_bin, qcow, ssport, serial, args.cpus, args.mem)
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
        "-o", "ConnectTimeout=30", "-o", "ServerAliveInterval=15",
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
        # Wait for the ssh TCP port, aborting early if qemu dies.
        deadline = time.time() + args.boot_timeout
        print(f"  waiting for ssh on :{ssport} (up to {args.boot_timeout}s)")
        opened = False
        while time.time() < deadline:
            if proc.poll() is not None:
                print("  qemu exited early; serial tail:", serial_tail())
                sys.exit("qemu exited before ssh")
            if wait_port(ssport, min(deadline, time.time() + 5)):
                opened = True
                break
        if not opened:
            print("  serial tail:", serial_tail(3000))
            sys.exit("ssh port never opened")
        # The port may open before sshd is ready; retry an actual command (quietly, every ~30s log).
        up = False
        attempt = 0
        while time.time() < deadline:
            attempt += 1
            r = subprocess.run(ssh_base + [f"{ssh_user}@127.0.0.1", "true"], capture_output=True)
            if r.returncode == 0:
                up = True
                break
            if attempt % 6 == 1:
                print(f"  ssh auth attempt {attempt}: {r.stderr.decode(errors='replace').strip()[:120]}")
            time.sleep(5)
        if not up:
            print("  serial tail:", serial_tail(3000))
            sys.exit("ssh never authenticated")

        # Grow the guest FILESYSTEM into the resized disk (qemu-img resize grew the block device; the fs
        # inside is still the original size, so installing rust ~2 GiB would fill it and pkg dies). Best
        # effort per OS; ignore failures.
        growfs = {
            "freebsd": "rootdev=$(mount | awk '/ \\/ /{print $1}'); disk=${rootdev%p*}; "
                       "gpart recover ${disk%p*} 2>/dev/null; "
                       "gpart resize -i 3 ${disk%p*} 2>/dev/null || gpart resize -i 4 ${disk%p*} 2>/dev/null; "
                       "growfs -y ${rootdev} 2>&1 | tail -2",
            "netbsd": "growfs / 2>&1 | tail -2 || resize_ffs -y /dev/${rootdev} 2>&1 | tail -2",
            "openbsd": "true",  # OpenBSD images usually auto-grow
            "omnios": "zpool online -e rpool $(zpool list -H -o name | head -1) 2>/dev/null; zfs set volsize=auto rpool/ROOT 2>/dev/null; true",
            "solaris": "zpool online -e rpool $(zpool list -H -o name | head -1) 2>/dev/null; true",
            "dragonflybsd": "growfs / 2>&1 | tail -2 || true",
            "haiku": "true",
            "hurd": "resize2fs $(findmnt -n -o SOURCE /) 2>/dev/null || true",
        }.get(args.os, "true")
        gr = subprocess.run(ssh_base + [f"{ssh_user}@127.0.0.1", "sh -c " + _sq(growfs)],
                            capture_output=True, text=True)
        if gr.stdout.strip():
            print("  growfs:", gr.stdout.strip()[:300])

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
            prep = ("export ASSUME_ALWAYS_YES=yes; pkg install -y rust curl")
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
        # Run the build DETACHED in the guest (setsid + logfile + done-marker), then poll with FRESH ssh
        # connections. A single long ssh session drops on a slow guest (pkg pulling 343 MiB over slirp,
        # then a full cargo release build); detaching makes the work independent of the connection.
        remote = ("rm -f /tmp/build.log /tmp/build.done; "
                  "nohup sh -c " + _sq(guest_script) + " > /tmp/build.log 2>&1; "
                  "echo $? > /tmp/build.done")
        run(ssh_base + [f"{ssh_user}@127.0.0.1",
                        "sh -c " + _sq(remote)], capture_output=True)
        # Poll for the done-marker (up to 40 min).
        build_deadline = time.time() + 2400
        done = False
        while time.time() < build_deadline:
            time.sleep(20)
            if proc.poll() is not None:
                print("  qemu exited during build; serial tail:", serial_tail(2000))
                break
            chk = subprocess.run(ssh_base + [f"{ssh_user}@127.0.0.1", "cat /tmp/build.done 2>/dev/null"],
                                 capture_output=True, text=True)
            if chk.stdout.strip() != "":
                done = True
                break
            print(f"  build running… ({int(time.time())})s")
        # Pull the full build log for diagnosis either way.
        log = subprocess.run(ssh_base + [f"{ssh_user}@127.0.0.1", "cat /tmp/build.log 2>/dev/null"],
                             capture_output=True, text=True)
        print("\n" + log.stdout[-6000:])
        if not done:
            sys.exit("guest build did not finish in time")
        code = subprocess.run(ssh_base + [f"{ssh_user}@127.0.0.1", "cat /tmp/build.done"],
                              capture_output=True, text=True).stdout.strip()
        if code not in ("0", ""):
            sys.exit(f"guest build failed (exit {code})")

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
