//! Windows: `cmd /d /s /c`, std process, `shutdown.exe`, `taskkill /F /T`.

use std::process::{Command as StdCommand, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::proto::pb;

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

pub struct Child {
    pid: u64,
    handle: Option<JoinHandle<(i32, Vec<u8>, Vec<u8>)>>,
    inner: Arc<Mutex<Option<std::process::Child>>>,
}

impl Child {
    pub fn pid(&self) -> u64 {
        self.pid
    }
    pub fn take_result(&mut self) -> (i32, Vec<u8>, Vec<u8>) {
        match self.handle.take() {
            Some(h) => h.join().unwrap_or((1, Vec::new(), Vec::new())),
            None => (1, Vec::new(), Vec::new()),
        }
    }
    pub fn kill(&self) {
        // Kill the whole tree: a shell's children would survive killing only the shell.
        let _ = StdCommand::new("taskkill.exe")
            .args(["/F", "/T", "/PID", &self.pid.to_string()])
            .status();
        if let Some(mut c) = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

pub fn command_argv(argv: &[String]) -> Command {
    Command { argv: argv.to_vec(), cwd: None, env: Vec::new() }
}

pub fn command_shell(line: &str) -> Command {
    Command {
        argv: vec!["cmd.exe".into(), "/d".into(), "/s".into(), "/c".into(), line.into()],
        cwd: None,
        env: Vec::new(),
    }
}

pub fn spawn(cmd: Command) -> std::io::Result<Child> {
    let (prog, args) =
        cmd.argv.split_first().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty argv"))?;
    let mut c = StdCommand::new(prog);
    c.args(args);
    if let Some(dir) = &cmd.cwd {
        c.current_dir(dir);
    }
    for kv in &cmd.env {
        if let Some((k, v)) = kv.split_once('=') {
            c.env(k, v);
        }
    }
    c.stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());
    let mut child = c.spawn()?;
    let pid = child.id() as u64;
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let inner = Arc::new(Mutex::new(Some(child)));
    let inner2 = Arc::clone(&inner);
    let handle = std::thread::spawn(move || {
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
                    Ok(st) => st.code().unwrap_or(1),
                    Err(_) => 1,
                },
                None => 1,
            }
        };
        (code, out_h.join().unwrap_or_default(), err_h.join().unwrap_or_default())
    });
    Ok(Child { pid, handle: Some(handle), inner })
}

pub fn is_root() -> bool {
    true // an agent runs with whatever access the service grants; no POSIX euid on Windows
}

pub fn do_shutdown(mode: pb::Mode2) {
    let flag = if mode == pb::Mode2::Reboot { "/r" } else { "/s" };
    let _ = StdCommand::new("shutdown.exe").args([flag, "/t", "0", "/f"]).status();
}

pub fn set_create_mode(_opts: &mut std::fs::OpenOptions, _mode: u32) {}

pub fn read_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, offset)
}

pub fn write_at(file: &mut std::fs::File, data: &[u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_write(data, offset)
}

pub fn mode_bits(md: &std::fs::Metadata) -> u32 {
    // No Unix mode on Windows; approximate 0644 for files, 0755 for dirs.
    let mut m = if md.is_dir() { 0o755 } else { 0o644 };
    if md.permissions().readonly() {
        m &= !0o222;
    }
    m
}
