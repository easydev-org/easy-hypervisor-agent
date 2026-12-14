//! PROTOCOL v2 WIRE: a varint length, then that many bytes of a serialized `Frame`.
//!
//! protobuf is not self-delimiting, so the length prefix is ours (a varint). One Frame per frame: read
//! a varint, read exactly that many bytes, decode. `maxFrame` bounds a single frame (a per-CHUNK bound,
//! not a per-file one — a 10 GiB file is many 4 MiB chunks).

use std::io::{self, Read, Write};

use crate::proto::{pb, Message};

/// Largest single Frame this agent will read (a chunk plus control fields, with room to spare).
pub const MAX_FRAME: usize = 16 << 20;

/// Serialize one Frame and write varint(len) + payload.
pub fn write_frame<W: Write>(w: &mut W, f: &pb::Frame) -> io::Result<()> {
    let mut body = Vec::with_capacity(f.encoded_len());
    f.encode(&mut body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {} bytes exceeds the {MAX_FRAME}-byte limit", body.len()),
        ));
    }
    write_uvarint(w, body.len() as u64)?;
    w.write_all(&body)?;
    w.flush()
}

/// Read varint(len) + payload and decode a Frame. EOF means the connection is done.
pub fn read_frame<R: Read>(r: &mut R) -> io::Result<pb::Frame> {
    let n = match read_uvarint(r)? {
        Some(n) => n,
        None => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
    };
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "zero-length frame"));
    }
    if n as usize > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {n} bytes exceeds the {MAX_FRAME}-byte limit"),
        ));
    }
    let mut buf = vec![0u8; n as usize];
    r.read_exact(&mut buf)?;
    pb::Frame::decode(&buf[..]).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn write_uvarint<W: Write>(w: &mut W, mut n: u64) -> io::Result<()> {
    let mut buf = [0u8; 10];
    let mut i = 0;
    loop {
        let mut b = (n & 0x7f) as u8;
        n >>= 7;
        if n != 0 {
            b |= 0x80;
        }
        buf[i] = b;
        i += 1;
        if n == 0 {
            break;
        }
    }
    w.write_all(&buf[..i])
}

fn read_uvarint<R: Read>(r: &mut R) -> io::Result<Option<u64>> {
    let mut result: u64 = 0;
    let mut shift = 0u32;
    loop {
        let mut byte = [0u8; 1];
        match r.read(&mut byte) {
            Ok(0) => return Ok(None), // clean EOF before any byte: no frame
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        let b = byte[0];
        if shift >= 64 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "frame length varint too long"));
        }
        result |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(Some(result));
        }
        shift += 7;
    }
}
