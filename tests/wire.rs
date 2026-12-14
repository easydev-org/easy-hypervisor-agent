//! End-to-end protocol tests: run the real `serve_stream` against a real TCP loopback socket and drive
//! it as the host would (varint frame in / frame out), proving ping, exec (async job), and file
//! get/put/list/delete/stat over the wire.

use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use easy_hypervisor_agent::proto::pb;

fn roundtrip(stream: &mut TcpStream, f: &pb::Frame) -> pb::Frame {
    easy_hypervisor_agent::frame::write_frame(stream, f).unwrap();
    easy_hypervisor_agent::frame::read_frame(stream).unwrap()
}

fn ping(id: u64) -> pb::Frame {
    pb::Frame {
        id,
        msg: Some(pb::frame::Msg::Req(pb::Request {
            auth: String::new(),
            op: Some(pb::request::Op::Ping(pb::PingRequest {})),
        })),
    }
}

#[test]
fn ping_pong() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        let _ = easy_hypervisor_agent::serve::serve_stream(&s, "");
    });
    std::thread::sleep(Duration::from_millis(50));
    let mut c = TcpStream::connect(addr).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let rep = roundtrip(&mut c, &ping(1));
    assert_eq!(rep.id, 1);
    match rep.msg {
        Some(pb::frame::Msg::Reply(r)) => {
            assert!(r.ok);
            assert!(matches!(r.body, Some(pb::reply::Body::Ping(pb::PingReply { pong: true }))));
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn exec_async_job_returns_output() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        let _ = easy_hypervisor_agent::serve::serve_stream(&s, "");
    });
    std::thread::sleep(Duration::from_millis(50));
    let mut c = TcpStream::connect(addr).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();

    // exec: echo a marker
    let exec = pb::Frame {
        id: 2,
        msg: Some(pb::frame::Msg::Req(pb::Request {
            auth: String::new(),
            op: Some(pb::request::Op::Exec(pb::ExecRequest {
                shell: "echo hello-agent; exit 7".into(),
                ..Default::default()
            })),
        })),
    };
    let rep = roundtrip(&mut c, &exec);
    let pid = match rep.msg {
        Some(pb::frame::Msg::Reply(r)) => match r.body {
            Some(pb::reply::Body::Exec(e)) => e.pid,
            other => panic!("no exec body: {other:?}"),
        },
        other => panic!("{other:?}"),
    };

    // job{wait:true} collects it.
    let job = pb::Frame {
        id: 3,
        msg: Some(pb::frame::Msg::Req(pb::Request {
            auth: String::new(),
            op: Some(pb::request::Op::Job(pb::JobRequest { pid, wait: true })),
        })),
    };
    let rep = roundtrip(&mut c, &job);
    match rep.msg {
        Some(pb::frame::Msg::Reply(r)) => match r.body {
            Some(pb::reply::Body::Job(j)) => {
                assert_eq!(j.state, "exited");
                assert_eq!(j.code, 7, "exit code");
                let out = String::from_utf8_lossy(&j.stdout);
                assert!(out.contains("hello-agent"), "stdout was {out:?}");
            }
            other => panic!("no job body: {other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

#[test]
fn file_put_get_list_delete_stat() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        let _ = easy_hypervisor_agent::serve::serve_stream(&s, "");
    });
    std::thread::sleep(Duration::from_millis(50));
    let mut c = TcpStream::connect(addr).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();

    let dir = std::env::temp_dir().join(format!("eha-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("f.txt");
    let p = path.to_string_lossy().into_owned();

    // put
    let put = pb::Frame {
        id: 10,
        msg: Some(pb::frame::Msg::Req(pb::Request {
            auth: String::new(),
            op: Some(pb::request::Op::FilePut(pb::FilePutRequest {
                path: p.clone(),
                data: b"hello file".to_vec(),
                mode: 0o644,
                append: false,
            })),
        })),
    };
    let rep = roundtrip(&mut c, &put);
    assert_reply_ok(&rep);

    // get
    let get = pb::Frame {
        id: 11,
        msg: Some(pb::frame::Msg::Req(pb::Request {
            auth: String::new(),
            op: Some(pb::request::Op::FileGet(pb::FileGetRequest { path: p.clone(), offset: 0, count: 0 })),
        })),
    };
    let rep = roundtrip(&mut c, &get);
    match rep.msg {
        Some(pb::frame::Msg::Reply(r)) => match r.body {
            Some(pb::reply::Body::FileGet(g)) => assert_eq!(g.data, b"hello file"),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }

    // stat
    let stat = pb::Frame {
        id: 12,
        msg: Some(pb::frame::Msg::Req(pb::Request {
            auth: String::new(),
            op: Some(pb::request::Op::FileStat(pb::FileStatRequest { path: p.clone() })),
        })),
    };
    let rep = roundtrip(&mut c, &stat);
    match rep.msg {
        Some(pb::frame::Msg::Reply(r)) => match r.body {
            Some(pb::reply::Body::FileStat(s)) => assert_eq!(s.size, 10),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }

    // list dir
    let list = pb::Frame {
        id: 13,
        msg: Some(pb::frame::Msg::Req(pb::Request {
            auth: String::new(),
            op: Some(pb::request::Op::FileList(pb::FileListRequest {
                path: dir.to_string_lossy().into_owned(),
            })),
        })),
    };
    let rep = roundtrip(&mut c, &list);
    match rep.msg {
        Some(pb::frame::Msg::Reply(r)) => match r.body {
            Some(pb::reply::Body::FileList(l)) => {
                assert!(l.entries.iter().any(|e| e.name == "f.txt"));
            }
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }

    // delete
    let del = pb::Frame {
        id: 14,
        msg: Some(pb::frame::Msg::Req(pb::Request {
            auth: String::new(),
            op: Some(pb::request::Op::FileDelete(pb::FileDeleteRequest { path: p.clone(), recursive: false })),
        })),
    };
    let rep = roundtrip(&mut c, &del);
    assert_reply_ok(&rep);
    assert!(!path.exists(), "file should be deleted");
    let _ = std::fs::remove_dir_all(&dir);
}

fn assert_reply_ok(rep: &pb::Frame) {
    match &rep.msg {
        Some(pb::frame::Msg::Reply(r)) => assert!(r.ok, "reply not ok: {:?}", r.error),
        other => panic!("expected reply, got {other:?}"),
    }
}
