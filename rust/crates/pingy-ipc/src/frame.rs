//! Wire framing for the widget <-> agent pipe.
//!
//! Each message is one **length-prefixed JSON** frame:
//!
//! ```text
//! +----------------+-------------------------------+
//! | u32 LE length  | UTF-8 JSON body (`length` B)  |
//! +----------------+-------------------------------+
//! ```
//!
//! Why JSON and not bincode (the plan offered either): the vendored tree
//! already carries `serde_json`, JSON needs no schema-version handshake to
//! stay readable, and a support engineer can eyeball the pipe traffic. The
//! cost — a few bytes per frame — is irrelevant at a 1–5 s probe cadence.
//!
//! These helpers are deliberately **synchronous and transport-agnostic**:
//! they take any [`Read`]/[`Write`], so they unit-test against an in-memory
//! buffer and the agent (Phase 3) can drive them over a real named pipe with
//! or without an async wrapper. `pingy-ipc` gains no async-runtime dependency
//! from this — keeping the air-gap vendored tree small (plan §5).

use std::io::{self, Read, Write};

use serde::de::DeserializeOwned;
use serde::Serialize;

/// Hard ceiling on a single frame's JSON body (8 MiB).
///
/// A snapshot of a few hundred targets is kilobytes; anything approaching
/// this is a desynced stream or a hostile peer, so [`read_message`] rejects
/// an oversized length prefix **before** allocating for it, rather than
/// letting a bogus 4 GiB length OOM the process.
pub const MAX_FRAME_LEN: usize = 8 * 1024 * 1024;

/// Serialize `msg` to JSON and write it as one length-prefixed frame.
///
/// Fails with [`io::ErrorKind::InvalidData`] if the encoded body exceeds
/// [`MAX_FRAME_LEN`] (so both ends agree on the same limit) or if
/// serialization itself fails. The frame is written with two `write_all`
/// calls; callers that need the bytes to hit the pipe atomically should wrap
/// `w` in a buffer and `flush` after (see [`write_message_flush`]).
pub fn write_message<W: Write, T: Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    let body = serde_json::to_vec(msg).map_err(json_to_io)?;
    if body.len() > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "outbound frame {} B exceeds MAX_FRAME_LEN {} B",
                body.len(),
                MAX_FRAME_LEN
            ),
        ));
    }
    // `len` fits u32: body.len() <= MAX_FRAME_LEN (8 MiB) < u32::MAX.
    let len = body.len() as u32;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(&body)?;
    Ok(())
}

/// Like [`write_message`], then `flush` — convenience for a request/response
/// turn where the peer is blocked waiting on this exact frame.
pub fn write_message_flush<W: Write, T: Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    write_message(w, msg)?;
    w.flush()
}

/// Read one frame, or `Ok(None)` at a **clean** end of stream.
///
/// "Clean" means EOF observed exactly on a frame boundary (no length byte was
/// available) — the normal signal that the peer closed the pipe. EOF partway
/// through a length prefix or body is a truncated frame and surfaces as
/// [`io::ErrorKind::UnexpectedEof`]. This lets a read loop terminate on
/// `Ok(None)` and treat every `Err` as a real fault.
pub fn try_read_message<R: Read, T: DeserializeOwned>(r: &mut R) -> io::Result<Option<T>> {
    let mut len_buf = [0u8; 4];

    // Probe one byte first so a boundary EOF is distinguishable from a
    // mid-frame EOF: 0 bytes here == peer closed cleanly.
    match r.read(&mut len_buf[..1])? {
        0 => return Ok(None),
        1 => {}
        n => unreachable!("read of a 1-byte slice returned {n}"),
    }
    r.read_exact(&mut len_buf[1..])?;

    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("inbound frame length {len} B exceeds MAX_FRAME_LEN {MAX_FRAME_LEN} B"),
        ));
    }

    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(json_to_io).map(Some)
}

/// Read exactly one frame, treating a clean EOF as an error.
///
/// Use this when a message is *required* (e.g. awaiting a `Welcome` right
/// after connecting); use [`try_read_message`] in a receive loop where EOF is
/// the expected exit.
pub fn read_message<R: Read, T: DeserializeOwned>(r: &mut R) -> io::Result<T> {
    try_read_message(r)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "stream closed before a frame was read",
        )
    })
}

/// Map a `serde_json` error onto an `io::Error` so the whole framing surface
/// speaks one error type. Encode/decode faults are malformed data, not I/O.
fn json_to_io(e: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClientMessage, ServerMessage, PROTOCOL_VERSION};

    #[test]
    fn round_trips_one_message() {
        let msg = ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
        };
        let mut buf = Vec::new();
        write_message(&mut buf, &msg).unwrap();

        let mut cursor = std::io::Cursor::new(buf);
        let back: ClientMessage = read_message(&mut cursor).unwrap();
        assert_eq!(back, msg);
    }

    #[test]
    fn frames_are_self_delimiting_in_a_stream() {
        // Two different-sized messages back to back must decode in order.
        let a = ServerMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
            agent_version: "0.1.0".into(),
        };
        let b = ClientMessage::GetSnapshot;
        let mut buf = Vec::new();
        write_message(&mut buf, &a).unwrap();
        write_message(&mut buf, &b).unwrap();

        let mut cursor = std::io::Cursor::new(buf);
        let got_a: ServerMessage = try_read_message(&mut cursor).unwrap().unwrap();
        let got_b: ClientMessage = try_read_message(&mut cursor).unwrap().unwrap();
        assert_eq!(got_a, a);
        assert_eq!(got_b, b);
        // Boundary EOF -> Ok(None), not an error.
        let end: Option<ClientMessage> = try_read_message(&mut cursor).unwrap();
        assert!(end.is_none());
    }

    #[test]
    fn length_prefix_is_u32_little_endian() {
        let msg = ClientMessage::GetSnapshot;
        let mut buf = Vec::new();
        write_message(&mut buf, &msg).unwrap();

        let body_len = serde_json::to_vec(&msg).unwrap().len();
        assert_eq!(&buf[..4], &(body_len as u32).to_le_bytes());
        assert_eq!(buf.len(), 4 + body_len);
    }

    #[test]
    fn clean_eof_before_any_byte_is_none() {
        let mut empty = std::io::Cursor::new(Vec::<u8>::new());
        let got: Option<ClientMessage> = try_read_message(&mut empty).unwrap();
        assert!(got.is_none());
        // The strict reader turns that same EOF into an error.
        let mut empty2 = std::io::Cursor::new(Vec::<u8>::new());
        let err = read_message::<_, ClientMessage>(&mut empty2).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn truncated_body_is_unexpected_eof_not_none() {
        let mut buf = Vec::new();
        write_message(&mut buf, &ClientMessage::GetSnapshot).unwrap();
        buf.pop(); // lop off the last body byte -> length promises more than exists
        let mut cursor = std::io::Cursor::new(buf);
        let err = try_read_message::<_, ClientMessage>(&mut cursor).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn oversized_length_prefix_is_rejected_before_alloc() {
        // A hostile/desynced 4 GiB length must be refused on the prefix alone,
        // without trying to allocate a 4 GiB body.
        let mut buf = u32::MAX.to_le_bytes().to_vec();
        buf.extend_from_slice(b"junk");
        let mut cursor = std::io::Cursor::new(buf);
        let err = try_read_message::<_, ClientMessage>(&mut cursor).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn malformed_json_body_is_invalid_data() {
        // Valid frame length, garbage payload.
        let body = b"{ not json";
        let mut buf = (body.len() as u32).to_le_bytes().to_vec();
        buf.extend_from_slice(body);
        let mut cursor = std::io::Cursor::new(buf);
        let err = try_read_message::<_, ClientMessage>(&mut cursor).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
