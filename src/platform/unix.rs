//! Unix (Linux, *BSD, illumos, Solaris, Haiku, Redox, macOS): POSIX process + shell + poweroff.

use std::fs::File;
use std::process::{Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::proto::pb;

/// How a command is launched. Built by `command_argv`/`command_shell`, spawned by the server.
pub struct Command {
    pub(crate) argv: Vec<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) env: Vec<String>,
}

impl Command {
    pub fn cwd(&mut self, dir: &str) {
        self.cwd = Some(dir.to_string());
    }
    pub fn env(&mut self, extra: &[String]) {
        self.env.extend_from_slice(extra);
    }
}

/// A spawned child plus its reaper thread producing (exit, stdout, stderr).
pub struct Child {
    pid: u64,
    handle: Option<JoinHandle<(i32, Vec<u8>, Vec<u8>)>>,
    inner: Arc<Mutex<Option<std::process::Child>>>,
    killed: Arc<AtomicBool>,
}

impl Child {
    pub fn pid(&self) -> u64 {
        self.pid
    }
    /// Join the reaper and return its result. Consumes the handle (idempotent via the server's cache).
    pub fn take_result(&mut self) -> (i32, Vec<u8>, Vec<u8>) {
        match self.handle.take() {
            Some(h) => h.join().unwrap_or((1, Vec::new(), Vec::new())),
            None => (1, Vec::new(), Vec::new()),
        }
    }
    pub fn kill(&self) {
        self.killed.store(true, Ordering::SeqCst);
        if let Some(mut c) = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take() {
            // Kill the process group so a shell's children die with it.
            let pid = c.id() as i32;
            unsafe {
                libc_kill(-pid, 9);
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

// A minimal `kill(-pgid, SIGKILL)` without pulling in the `libc` crate on every target: fall back to
// the std kill for the child itself; the group kill is best-effort via the shell.
#[cfg(any(target_os = "linux", target_os = "android"))]
unsafe fn libc_kill(pid: i32, sig: i32) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let _ = kill(pid, sig);
}
#[cfg(not(any(target_os = "linux", target_os = "android")))]
unsafe fn libc_kill(_pid: i32, _sig: i32) {
    // No portable group-kill without libc; the child itself is still killed below.
}

/// The argv prefix a `shell` line is appended to. Chosen by what actually exists.
pub fn default_shell() -> Vec<String> {
    for sh in ["/bin/sh", "/usr/bin/sh", "/system/bin/sh"] {
        if std::path::Path::new(sh).exists() {
            return vec![sh.to_string(), "-c".to_string()];
        }
    }
    vec!["/bin/sh".to_string(), "-c".to_string()]
}

pub fn command_argv(argv: &[String]) -> Command {
    Command { argv: argv.to_vec(), cwd: None, env: Vec::new() }
}

pub fn command_shell(line: &str) -> Command {
    let mut argv = default_shell();
    argv.push(line.to_string());
    Command { argv, cwd: None, env: Vec::new() }
}

/// Spawn `cmd`, capturing stdout/stderr; the reaper runs on a detached thread inside `Child`.
pub fn spawn(cmd: Command) -> std::io::Result<Child> {
    let (prog, args) = cmd
        .argv
        .split_first()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty argv"))?;
    let mut c = StdCommand::new(prog);
    c.args(args);
    if let Some(dir) = &cmd.cwd {
        c.current_dir(dir);
    }
    // Always hand the child a usable environment: an agent started by `nohup` has no PATH, so bare tool
    // names would be 'command not found'. Start from ours, then extend with any the caller passed.
    if !cmd.env.is_empty() {
        for kv in &cmd.env {
            if let Some((k, v)) = kv.split_once('=') {
                c.env(k, v);
            }
        }
    }
    c.stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());
    // Own process group so a group kill reaches the shell's children.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    let mut child = c.spawn()?;
    let pid = child.id() as u64;
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let inner = Arc::new(Mutex::new(Some(child)));
    let inner2 = Arc::clone(&inner);
    let handle = std::thread::spawn(move || {
        // Drain pipes concurrently to avoid a full-pipe deadlock on a chatty child.
        let out_h = std::thread::spawn(move || {
            let mut v = Vec::new();
            if let Some(mut p) = out.take() {
                use std::io::Read;
                let _ = p.read_to_end(&mut v);
            }
            v
        });
        let err_h = std::thread::spawn(move || {
            let mut v = Vec::new();
            if let Some(mut p) = err.take() {
                use std::io::Read;
                let _ = p.read_to_end(&mut v);
            }
            v
        });
        let code = {
            let mut guard = inner2.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_mut() {
                Some(ch) => match ch.wait() {
                    Ok(st) => {
                        #[cfg(unix)]
                        {
                            use std::os::unix::process::ExitStatusExt;
                            st.code().unwrap_or_else(|| 128 + st.signal().unwrap_or(0))
                        }
                        #[cfg(not(unix))]
                        {
                            st.code().unwrap_or(1)
                        }
                    }
                    Err(_) => 1,
                },
                None => 1,
            }
        };
        let o = out_h.join().unwrap_or_default();
        let e = err_h.join().unwrap_or_default();
        (code, o, e)
    });
    Ok(Child { pid, handle: Some(handle), inner, killed: Arc::new(AtomicBool::new(false)) })
}

pub fn is_root() -> bool {
    // `id -u` == 0 without pulling libc; cheap and portable across the Unix targets we ship.
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
        .unwrap_or(false)
}

pub fn do_shutdown(mode: pb::Mode2) {
    // Solaris/illumos shutdown(8) uses `-i<runlevel> -g<grace> -y`, not the BSD `-p now` form.
    // Using the wrong form leaves the filesystem dirty (or never powers off).
    #[cfg(any(target_os = "solaris", target_os = "illumos"))]
    let cmds: &[&[&str]] = match mode {
        // /usr/sbin/shutdown is a wrapper that fails with "can't check user id" when started by a
        // daemon without a tty; init(1) itself does the clean runlevel transition (5=poweroff,
        // 6=reboot, 0=halt).
        pb::Mode2::Reboot => &[&["/sbin/init", "6"]],
        pb::Mode2::Halt => &[&["/sbin/init", "0"]],
        _ => &[&["/sbin/init", "5"]],
    };
    #[cfg(not(any(target_os = "solaris", target_os = "illumos")))]
    let cmds: &[&[&str]] = match mode {
        pb::Mode2::Reboot => &[&["reboot"], &["systemctl", "reboot"], &["shutdown", "-r", "now"]],
        pb::Mode2::Halt => &[&["halt", "-p"], &["systemctl", "halt"], &["shutdown", "-h", "now"]],
        _ => &[&["poweroff"], &["systemctl", "poweroff"], &["shutdown", "-p", "now"]],
    };
    for c in cmds {
        let (prog, args) = c.split_first().unwrap();
        if which(prog) {
            let _ = StdCommand::new(prog).args(args).status();
            return;
        }
    }
}

fn which(prog: &str) -> bool {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            if dir.join(prog).exists() {
                return true;
            }
        }
    }
    std::path::Path::new("/sbin").join(prog).exists()
        || std::path::Path::new("/usr/sbin").join(prog).exists()
}

/// Set the create-mode on an OpenOptions (Unix permission bits).
pub fn set_create_mode(opts: &mut std::fs::OpenOptions, mode: u32) {
    use std::os::unix::fs::OpenOptionsExt;
    opts.mode(mode);
}

/// Positioned read (`pread`).
pub fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

/// Positioned write (`pwrite`).
pub fn write_at(file: &mut File, data: &[u8], offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.write_at(data, offset)
}

/// Full Unix mode bits (type + permission).
pub fn mode_bits(md: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt;
    md.mode()
}
