//! THE OPS — dispatch on the protobuf oneof. Portable: only the shell/poweroff/netinfo bits differ by
//! OS (platform.rs); the vocabulary and semantics do not. Mirrors the Go `server.go` byte-for-byte.

use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::platform::{self, Child, Command};
use crate::proto::pb;
use crate::VERSION;

pub struct Server {
    token: String,
    inner: Mutex<Inner>,
}

struct Inner {
    jobs: HashMap<u64, Arc<Job>>,
    streams: HashMap<u32, Stream>,
    next_stream: u32,
}

struct Job {
    child: Mutex<Child>,
    done: Mutex<Option<JobResult>>,
}

struct JobResult {
    code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

struct Stream {
    file: File,
    write: bool,
    bytes: u64,
    hasher: Option<Sha256>,
}

impl Server {
    pub fn new(token: String) -> Self {
        Server {
            token,
            inner: Mutex::new(Inner { jobs: HashMap::new(), streams: HashMap::new(), next_stream: 0 }),
        }
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---- reply helpers ----

    fn reply(id: u64, r: pb::Reply) -> pb::Frame {
        pb::Frame { id, msg: Some(pb::frame::Msg::Reply(r)) }
    }

    fn ok(id: u64, body: Option<pb::reply::Body>) -> pb::Frame {
        Server::reply(id, pb::Reply { ok: true, error: None, body })
    }

    fn err(id: u64, code: &str, msg: impl Into<String>) -> pb::Frame {
        Server::reply(
            id,
            pb::Reply { ok: false, error: Some(pb::Error { code: code.into(), message: msg.into() }), body: None },
        )
    }

    // ---- dispatch ----

    pub fn handle(&self, f: &pb::Frame) -> pb::Frame {
        let req = match &f.msg {
            Some(pb::frame::Msg::Req(r)) => r,
            _ => return Server::err(f.id, "bad_frame", "frame has no `req`"),
        };
        if !self.token.is_empty() && req.auth != self.token {
            return Server::err(f.id, "unauth", "missing or wrong `auth`");
        }
        let op = match &req.op {
            Some(o) => o,
            None => return Server::err(f.id, "bad_frame", "request has no `op`"),
        };
        use pb::request::Op;
        match op {
            Op::Ping(_) => Server::ok(f.id, Some(pb::reply::Body::Ping(pb::PingReply { pong: true }))),
            Op::Info(_) => Server::ok(
                f.id,
                Some(pb::reply::Body::Info(pb::InfoReply {
                    version: VERSION.to_string(),
                    protocol: 2,
                    os: std::env::consts::OS.to_string(),
                    arch: std::env::consts::ARCH.to_string(),
                    privileged: platform::is_root(),
                    ops: supported_ops(),
                })),
            ),
            Op::Exec(e) => self.op_exec(f.id, e),
            Op::ExecStatus(s) => self.op_exec_status(f.id, s),
            Op::Job(j) => self.op_job(f.id, j),
            Op::Kill(k) => self.op_kill(f.id, k),
            Op::FileGet(g) => self.op_file_get(f.id, g),
            Op::FilePut(p) => self.op_file_put(f.id, p),
            Op::FileStat(s) => self.op_file_stat(f.id, s),
            Op::FileList(l) => self.op_file_list(f.id, l),
            Op::FileOpen(o) => self.op_file_open(f.id, o),
            Op::FileRead(r) => self.op_file_read(f.id, r),
            Op::FileWriteStart(w) => self.op_file_write_start(f.id, w),
            Op::FileClose(c) => self.op_file_close(f.id, c),
            Op::Shutdown(s) => self.op_shutdown(f.id, s),
            Op::FileDelete(d) => self.op_file_delete(f.id, d),
        }
    }

    // ---- execute ----

    fn op_exec(&self, id: u64, b: &pb::ExecRequest) -> pb::Frame {
        let mut cmd: Command = if !b.argv.is_empty() {
            platform::command_argv(&b.argv)
        } else if !b.shell.is_empty() {
            platform::command_shell(&b.shell)
        } else {
            return Server::err(id, "bad_body", "`exec` needs `shell` or `argv`");
        };
        if !b.cwd.is_empty() {
            cmd.cwd(&b.cwd);
        }
        cmd.env(&b.env);

        let child = match platform::spawn(cmd) {
            Ok(c) => c,
            Err(e) => return Server::err(id, "bad_body", format!("starting the command: {e}")),
        };
        let pid = child.pid();
        let job = Arc::new(Job { child: Mutex::new(child), done: Mutex::new(None) });
        self.inner().jobs.insert(pid, Arc::clone(&job));

        // Detached reaper: join the child's reaper thread, stash (code, out, err).
        std::thread::spawn(move || {
            let result = {
                let mut c = job.child.lock().unwrap_or_else(|e| e.into_inner());
                c.take_result()
            };
            *job.done.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(JobResult { code: result.0, stdout: result.1, stderr: result.2 });
        });

        Server::ok(id, Some(pb::reply::Body::Exec(pb::ExecReply { pid })))
    }

    fn take_done(job: &Job) -> Option<(i32, Vec<u8>, Vec<u8>)> {
        job.done.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|r| (r.code, r.stdout.clone(), r.stderr.clone()))
    }

    fn op_exec_status(&self, id: u64, b: &pb::ExecStatusRequest) -> pb::Frame {
        let job = self.inner().jobs.get(&b.pid).cloned();
        let Some(job) = job else {
            return Server::err(id, "no_job", format!("no job for pid {}", b.pid));
        };
        match Server::take_done(&job) {
            Some((code, out, err)) => Server::ok(
                id,
                Some(pb::reply::Body::ExecStatus(pb::ExecStatusReply {
                    exited: true,
                    exitcode: code,
                    signal: 0,
                    out_data: out,
                    err_data: err,
                    out_truncated: false,
                    err_truncated: false,
                })),
            ),
            None => Server::ok(
                id,
                Some(pb::reply::Body::ExecStatus(pb::ExecStatusReply { exited: false, ..Default::default() })),
            ),
        }
    }

    fn op_job(&self, id: u64, b: &pb::JobRequest) -> pb::Frame {
        let job = self.inner().jobs.get(&b.pid).cloned();
        let Some(job) = job else {
            return Server::err(id, "no_job", format!("no job for pid {}", b.pid));
        };
        if b.wait {
            loop {
                if let Some(done) = Server::take_done(&job) {
                    return Server::ok(
                        id,
                        Some(pb::reply::Body::Job(pb::JobReply {
                            state: "exited".into(),
                            code: done.0,
                            stdout: done.1,
                            stderr: done.2,
                        })),
                    );
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        match Server::take_done(&job) {
            Some((code, out, err)) => Server::ok(
                id,
                Some(pb::reply::Body::Job(pb::JobReply { state: "exited".into(), code, stdout: out, stderr: err })),
            ),
            None => Server::ok(
                id,
                Some(pb::reply::Body::Job(pb::JobReply { state: "running".into(), ..Default::default() })),
            ),
        }
    }

    fn op_kill(&self, id: u64, b: &pb::KillRequest) -> pb::Frame {
        let job = self.inner().jobs.get(&b.pid).cloned();
        let Some(job) = job else {
            return Server::err(id, "no_job", format!("no job for pid {}", b.pid));
        };
        job.child.lock().unwrap_or_else(|e| e.into_inner()).kill();
        Server::ok(id, None)
    }

    // ---- files ----

    fn op_file_get(&self, id: u64, b: &pb::FileGetRequest) -> pb::Frame {
        let data = match std::fs::read(&b.path) {
            Ok(d) => d,
            Err(e) => return Server::err(id, "bad_body", e.to_string()),
        };
        let mut off = b.offset as usize;
        if off > data.len() {
            off = data.len();
        }
        let tail = &data[off..];
        let count = b.count as usize;
        let (slice, eof) = if count > 0 && count < tail.len() { (&tail[..count], false) } else { (tail, true) };
        Server::ok(id, Some(pb::reply::Body::FileGet(pb::FileGetReply { data: slice.to_vec(), eof })))
    }

    fn op_file_put(&self, id: u64, b: &pb::FilePutRequest) -> pb::Frame {
        if let Some(parent) = Path::new(&b.path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).write(true);
        if b.append {
            opts.append(true);
        } else {
            opts.truncate(true);
        }
        if b.mode != 0 {
            platform::set_create_mode(&mut opts, b.mode);
        }
        let mut f = match opts.open(&b.path) {
            Ok(f) => f,
            Err(e) => return Server::err(id, "bad_body", e.to_string()),
        };
        let n = match f.write(&b.data) {
            Ok(n) => n,
            Err(e) => return Server::err(id, "bad_body", e.to_string()),
        };
        Server::ok(id, Some(pb::reply::Body::FilePut(pb::FilePutReply { wrote: n as u64 })))
    }

    fn op_file_stat(&self, id: u64, b: &pb::FileStatRequest) -> pb::Frame {
        let md = match std::fs::symlink_metadata(&b.path) {
            Ok(m) => m,
            Err(e) => return Server::err(id, "bad_body", e.to_string()),
        };
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Server::ok(
            id,
            Some(pb::reply::Body::FileStat(pb::FileStatReply {
                size: md.len(),
                mode: mode_bits(&md),
                mtime_unix: mtime,
                is_dir: md.is_dir(),
                symlink: md.file_type().is_symlink(),
            })),
        )
    }

    fn op_file_list(&self, id: u64, b: &pb::FileListRequest) -> pb::Frame {
        let rd = match std::fs::read_dir(&b.path) {
            Ok(r) => r,
            Err(e) => return Server::err(id, "bad_body", e.to_string()),
        };
        let mut entries = Vec::new();
        for e in rd.flatten() {
            let md = e.metadata().ok();
            let ft = e.file_type().ok();
            entries.push(pb::DirEntry {
                name: e.file_name().to_string_lossy().into_owned(),
                size: md.as_ref().map(|m| m.len()).unwrap_or(0),
                mode: md.as_ref().map(mode_bits).unwrap_or(0),
                is_dir: ft.map(|t| t.is_dir()).unwrap_or(false),
                symlink: ft.map(|t| t.is_symlink()).unwrap_or(false),
            });
        }
        Server::ok(id, Some(pb::reply::Body::FileList(pb::FileListReply { entries })))
    }

    // ---- streamed transfer ----

    fn op_file_open(&self, id: u64, b: &pb::FileOpenRequest) -> pb::Frame {
        let write = b.mode == pb::Mode::Write as i32;
        if write {
            if let Some(parent) = Path::new(&b.path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let mut opts = std::fs::OpenOptions::new();
        if write {
            opts.create(true).write(true).truncate(true);
        } else {
            opts.read(true);
        }
        let file = match opts.open(&b.path) {
            Ok(f) => f,
            Err(e) => return Server::err(id, "bad_body", e.to_string()),
        };
        let size = if write { 0 } else { file.metadata().map(|m| m.len()).unwrap_or(0) };
        let mut inner = self.inner();
        inner.next_stream += 1;
        let sid = inner.next_stream;
        inner
            .streams
            .insert(sid, Stream { file, write, bytes: 0, hasher: if write { Some(Sha256::new()) } else { None } });
        Server::ok(id, Some(pb::reply::Body::FileOpen(pb::FileOpenReply { stream: sid, size })))
    }

    fn op_file_read(&self, id: u64, b: &pb::FileReadRequest) -> pb::Frame {
        let max = if b.max == 0 { 4 << 20 } else { b.max as usize };
        let mut inner = self.inner();
        let Some(st) = inner.streams.get_mut(&b.stream) else {
            return Server::err(id, "no_stream", format!("no read stream {}", b.stream));
        };
        if st.write {
            return Server::err(id, "no_stream", format!("no read stream {}", b.stream));
        }
        let mut buf = vec![0u8; max];
        let n = match platform::read_at(&st.file, &mut buf, b.offset) {
            Ok(n) => n,
            Err(e) => return Server::err(id, "bad_body", e.to_string()),
        };
        let eof = n < max;
        drop(inner);
        pb::Frame {
            id,
            msg: Some(pb::frame::Msg::Chunk(pb::FileChunk { stream: b.stream, offset: b.offset, eof, data: buf[..n].to_vec() })),
        }
    }

    fn op_file_write_start(&self, id: u64, b: &pb::FileWriteStart) -> pb::Frame {
        match self.inner().streams.get(&b.stream) {
            Some(st) if st.write => Server::ok(id, None),
            _ => Server::err(id, "no_stream", format!("no write stream {}", b.stream)),
        }
    }

    fn op_file_close(&self, id: u64, b: &pb::FileCloseRequest) -> pb::Frame {
        let st = self.inner().streams.remove(&b.stream);
        let Some(mut st) = st else {
            return Server::err(id, "no_stream", format!("no stream {}", b.stream));
        };
        let _ = st.file.flush();
        let _ = st.file.sync_all();
        let sum = st.hasher.take().map(|h| h.finalize().to_vec()).unwrap_or_default();
        Server::ok(id, Some(pb::reply::Body::FileClose(pb::FileCloseReply { bytes: st.bytes, sha256: sum })))
    }

    pub fn handle_chunk(&self, f: &pb::Frame) -> pb::Frame {
        let ch = match &f.msg {
            Some(pb::frame::Msg::Chunk(c)) => c,
            _ => return Server::err(f.id, "bad_frame", "frame has no `chunk`"),
        };
        let mut inner = self.inner();
        let Some(st) = inner.streams.get_mut(&ch.stream) else {
            return Server::err(f.id, "no_stream", format!("no write stream {}", ch.stream));
        };
        if !st.write {
            return Server::err(f.id, "no_stream", format!("no write stream {}", ch.stream));
        }
        if let Err(e) = platform::write_at(&mut st.file, &ch.data, ch.offset) {
            return Server::err(f.id, "bad_body", e.to_string());
        }
        st.bytes += ch.data.len() as u64;
        if let Some(h) = st.hasher.as_mut() {
            h.update(&ch.data);
        }
        Server::ok(f.id, None)
    }

    // ---- power / query ----

    fn op_file_delete(&self, id: u64, b: &pb::FileDeleteRequest) -> pb::Frame {
        let path = Path::new(&b.path);
        let res = if b.recursive {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        };
        match res {
            Ok(()) => Server::ok(id, Some(pb::reply::Body::FileDelete(pb::FileDeleteReply { removed: true }))),
            Err(e) => Server::err(id, "bad_body", e.to_string()),
        }
    }
    fn op_shutdown(&self, id: u64, b: &pb::ShutdownRequest) -> pb::Frame {
        let mode = b.mode();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            platform::do_shutdown(mode);
        });
        Server::ok(id, Some(pb::reply::Body::Shutdown(pb::ShutdownReply { accepted: true })))
    }
}

fn supported_ops() -> Vec<String> {
    [
        "ping", "info", "exec", "exec_status", "job", "kill", "file_get", "file_put", "file_stat", "file_list",
        "file_open", "file_read", "file_write_start", "file_close", "shutdown", "file_delete",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Full Unix mode bits (type + permission).
pub fn mode_bits(md: &std::fs::Metadata) -> u32 {
    platform::mode_bits(md)
}
