//! THE REQUEST LOOP — concurrent. Each Frame is handled on its own thread and replies are written under
//! one lock, matched to requests by Frame.id, so a blocking `job{wait}` or a large streamed file never
//! stalls a `ping` or `exec` on the same connection. `MAX_IN_FLIGHT` is the backpressure that stops a
//! flood from spawning unbounded threads/processes inside the guest.
//!
//! Concurrency model: a small fixed thread pool drains a bounded channel of decoded Frames; each worker
//! handles one Frame and writes its reply under the shared write lock. No per-request thread is spawned,
//! so a flood cannot exhaust the guest even before MAX_IN_FLIGHT matters.

use std::io;
use std::net::TcpStream;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use crate::frame::{read_frame, write_frame};
use crate::proto::pb;
use crate::server::Server;

/// Requests handled at once on one connection (thread-pool size = backpressure width).
const MAX_IN_FLIGHT: usize = 64;

/// Serve Frames over `stream` until the connection ends.
pub fn serve_stream(stream: &TcpStream, token: &str) -> io::Result<()> {
    let mut reader = stream.try_clone()?;
    let out = Arc::new(Mutex::new(stream.try_clone()?));

    let server = Arc::new(Server::new(token.to_string()));
    let (tx, rx) = mpsc::sync_channel::<pb::Frame>(MAX_IN_FLIGHT);
    let rx = Arc::new(Mutex::new(rx));

    let mut workers = Vec::new();
    for _ in 0..MAX_IN_FLIGHT {
        let rx = Arc::clone(&rx);
        let out = Arc::clone(&out);
        let server = Arc::clone(&server);
        workers.push(std::thread::spawn(move || loop {
            let frame = {
                let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
                match guard.recv() {
                    Ok(f) => f,
                    Err(_) => return, // sender dropped: connection done
                }
            };
            // A chunk carries data for an open write stream; everything else is a Request.
            let reply = if matches!(frame.msg, Some(crate::proto::pb::frame::Msg::Chunk(_))) {
                server.handle_chunk(&frame)
            } else {
                server.handle(&frame)
            };
            let mut w = out.lock().unwrap_or_else(|e| e.into_inner());
            // A write failure ends this worker; the reader will also see the broken pipe.
            let _ = write_frame(&mut *w, &reply);
        }));
    }

    // Read loop: decode Frames and hand them to the pool. Stops on EOF / bad frame / closed socket.
    let read_result = loop {
        match read_frame(&mut reader) {
            Ok(f) => {
                if tx.send(f).is_err() {
                    break Ok(()); // workers gone
                }
            }
            Err(e) => break Err(e),
        }
    };

    drop(tx); // closing the channel lets workers drain and exit
    for w in workers {
        let _ = w.join();
    }
    read_result
}
