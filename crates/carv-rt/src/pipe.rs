//! Typed pipelines (P6.3): how a program started by the shell gets its arguments, reads the
//! values the previous stage wrote and writes values to the next.
//!
//! The shell (`userland/sh`) starts each external stage of a pipeline with a capability to an
//! endpoint of its own in slot [`PIPE_SLOT`], badged with the stage's number, and serves these
//! calls on it. Values travel as their `carv_value::cbor` encoding, at most
//! [`MAX_VALUE_BYTES`] each, split into chunks that fit a message:
//!
//! | Label | Request words | Reply |
//! |---|---|---|
//! | [`ARGS`] | 0: offset | [`DATA`] chunk of the encoded argument list (a `Value::List`) |
//! | [`NEXT`] | — | [`DATA`] first chunk of the next input value, or [`END`] when there is none |
//! | [`CHUNK`] | 0: offset | [`DATA`] chunk of the current input value |
//! | [`EMIT`] | 0: total length, 1: offset, 2–5: up to 32 bytes | [`DATA`] (empty) once taken, or [`REFUSED`] |
//!
//! A [`DATA`] reply carries the whole value's length in word 0 and up to 40 bytes from the
//! requested offset in words 1–5 (packed little-endian, eight per word). An [`EMIT`]ted value
//! must be sent in order, from offset 0; the shell decodes it once the last chunk arrives and
//! refuses one that is too long, out of order or not a value. A stage ends when its thread does.
//!
//! This is an ordinary IPC protocol between user programs, not kernel ABI. The encoding and the
//! reassembly are pure and host-tested; `args`, `next` and `emit` are the program side, on the
//! kernel target.

use alloc::vec::Vec;

use carv_abi::{MESSAGE_WORDS, Message, MessageInfo};

/// The slot of a pipeline stage's capability to the shell's endpoint.
pub const PIPE_SLOT: u64 = carv_abi::init::FIRST_FREE + 16;
/// Longest encoded value a pipeline carries.
pub const MAX_VALUE_BYTES: usize = 1 << 20;

/// Request: a chunk of the argument list.
pub const ARGS: u64 = 0x7069_7001;
/// Request: move to the next input value and return its first chunk.
pub const NEXT: u64 = 0x7069_7002;
/// Request: a chunk of the current input value.
pub const CHUNK: u64 = 0x7069_7003;
/// Request: a chunk of an output value.
pub const EMIT: u64 = 0x7069_7004;
/// Reply: a chunk (or, to [`EMIT`], the chunk was taken).
pub const DATA: u64 = 0x7069_7010;
/// Reply to [`NEXT`]: no more input.
pub const END: u64 = 0x7069_7011;
/// Reply: the request was refused (malformed, out of order, too long, not a value).
pub const REFUSED: u64 = 0x7069_7012;

/// Bytes in a [`DATA`] reply chunk (words 1–5).
pub const DATA_CHUNK: usize = 8 * (MESSAGE_WORDS - 1);
/// Bytes in an [`EMIT`] chunk (words 2–5).
pub const EMIT_CHUNK: usize = 8 * (MESSAGE_WORDS - 2);

/// A request a stage sends the shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// [`ARGS`] from this offset.
    Args(usize),
    /// [`NEXT`].
    Next,
    /// [`CHUNK`] from this offset.
    Chunk(usize),
    /// [`EMIT`]: the value's total length, this chunk's offset and bytes.
    Emit {
        /// The whole encoded value's length.
        total: usize,
        /// Where this chunk starts.
        offset: usize,
        /// The chunk.
        bytes: Vec<u8>,
    },
}

impl Request {
    /// Decodes a request, or `None` if the label or layout is wrong.
    pub fn parse(m: &Message) -> Option<Self> {
        let words = m.info.words();
        let word = |i: usize| (words > i).then(|| usize::try_from(m.words[i]).ok())?;
        match m.label {
            ARGS => Some(Request::Args(word(0)?)),
            NEXT => Some(Request::Next),
            CHUNK => Some(Request::Chunk(word(0)?)),
            EMIT => {
                let total = word(0)?;
                let offset = word(1)?;
                let n = total.checked_sub(offset)?.min(EMIT_CHUNK);
                if words < 2 + n.div_ceil(8) {
                    return None;
                }
                Some(Request::Emit {
                    total,
                    offset,
                    bytes: unpack(&m.words[2..], n),
                })
            }
            _ => None,
        }
    }

    /// Encodes the request.
    pub fn message(&self) -> Message {
        match self {
            Request::Args(offset) => words_message(ARGS, &[*offset as u64], &[]),
            Request::Next => words_message(NEXT, &[], &[]),
            Request::Chunk(offset) => words_message(CHUNK, &[*offset as u64], &[]),
            Request::Emit {
                total,
                offset,
                bytes,
            } => words_message(EMIT, &[*total as u64, *offset as u64], bytes),
        }
    }
}

/// The [`DATA`] reply holding the chunk of `value` that starts at `offset` (empty past its end).
pub fn data_reply(value: &[u8], offset: usize) -> Message {
    let start = offset.min(value.len());
    let end = (start + DATA_CHUNK).min(value.len());
    words_message(DATA, &[value.len() as u64], &value[start..end])
}

/// A reply with `label` and no words ([`END`], [`REFUSED`]).
pub fn bare_reply(label: u64) -> Message {
    words_message(label, &[], &[])
}

/// Reads a [`DATA`] reply to a request for `offset`: the value's total length and the chunk, or
/// `None` if it is malformed (wrong label, a chunk that does not fit, a total past
/// [`MAX_VALUE_BYTES`]).
pub fn parse_data(m: &Message, offset: usize) -> Option<(usize, Vec<u8>)> {
    if m.label != DATA || m.info.words() == 0 {
        return None;
    }
    let total = usize::try_from(m.words[0])
        .ok()
        .filter(|&t| t <= MAX_VALUE_BYTES)?;
    let n = total.checked_sub(offset)?.min(DATA_CHUNK);
    if m.info.words() < 1 + n.div_ceil(8) {
        return None;
    }
    Some((total, unpack(&m.words[1..], n)))
}

/// The [`EMIT`] requests that send `value`, in order.
pub fn emit_requests(value: &[u8]) -> impl Iterator<Item = Request> + '_ {
    let total = value.len();
    // An empty value still takes one request.
    let chunks = total.div_ceil(EMIT_CHUNK).max(1);
    (0..chunks).map(move |i| {
        let offset = i * EMIT_CHUNK;
        Request::Emit {
            total,
            offset,
            bytes: value[offset..(offset + EMIT_CHUNK).min(total)].to_vec(),
        }
    })
}

/// Why the shell refused an [`EMIT`] chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmitError {
    /// The value is longer than [`MAX_VALUE_BYTES`].
    TooLong,
    /// The chunk does not continue the value being assembled.
    OutOfOrder,
}

/// Reassembles [`EMIT`]ted values on the shell's side.
#[derive(Debug, Default)]
pub struct Assembler {
    total: usize,
    buf: Vec<u8>,
}

impl Assembler {
    /// Nothing assembled yet.
    pub const fn new() -> Self {
        Self {
            total: 0,
            buf: Vec::new(),
        }
    }

    /// Takes one chunk; returns the encoded value once its last chunk has arrived. An error
    /// drops what was assembled.
    pub fn push(
        &mut self,
        total: usize,
        offset: usize,
        bytes: &[u8],
    ) -> Result<Option<Vec<u8>>, EmitError> {
        if total > MAX_VALUE_BYTES {
            self.buf.clear();
            return Err(EmitError::TooLong);
        }
        let fresh = offset == 0;
        if (!fresh && (total != self.total || offset != self.buf.len()))
            || offset + bytes.len() > total
            || (bytes.len() < EMIT_CHUNK.min(total - offset))
        {
            self.buf.clear();
            return Err(EmitError::OutOfOrder);
        }
        if fresh {
            self.buf.clear();
            self.total = total;
        }
        self.buf.extend_from_slice(bytes);
        if self.buf.len() == total {
            return Ok(Some(core::mem::take(&mut self.buf)));
        }
        Ok(None)
    }
}

fn words_message(label: u64, head: &[u64], bytes: &[u8]) -> Message {
    let mut m = Message {
        label,
        ..Message::default()
    };
    m.words[..head.len()].copy_from_slice(head);
    for (i, chunk) in bytes.chunks(8).enumerate() {
        let mut word = [0u8; 8];
        word[..chunk.len()].copy_from_slice(chunk);
        m.words[head.len() + i] = u64::from_le_bytes(word);
    }
    m.info = MessageInfo::new(head.len() + bytes.len().div_ceil(8), 0).unwrap_or_default();
    m
}

fn unpack(words: &[u64], n: usize) -> Vec<u8> {
    let mut out: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    out.truncate(n);
    out
}

/// Why a pipeline call failed, on the program's side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeError {
    /// The call itself failed (no shell behind [`PIPE_SLOT`]: the program was not started by
    /// the shell).
    Sys(crate::SysError),
    /// The shell's reply was malformed or did not decode.
    BadReply,
    /// The shell refused the value.
    Refused,
}

#[cfg(target_os = "none")]
pub use target::{args, emit, next};

#[cfg(target_os = "none")]
mod target {
    use alloc::vec::Vec;

    use carv_value::{Value, cbor};

    use super::{
        DATA, END, MAX_VALUE_BYTES, PIPE_SLOT, PipeError, Request, emit_requests, parse_data,
    };
    use crate::sys;

    /// The arguments the shell started this stage with.
    pub fn args() -> Result<Vec<Value>, PipeError> {
        match fetch(Request::Args)? {
            Some(Value::List(items)) => Ok(items),
            _ => Err(PipeError::BadReply),
        }
    }

    /// The next input value, or `None` once the previous stage's output is used up.
    pub fn next() -> Result<Option<Value>, PipeError> {
        let mut m = Request::Next.message();
        let label = sys::call(PIPE_SLOT, &mut m).map_err(PipeError::Sys)?;
        if label == END {
            return Ok(None);
        }
        let (total, first) = parse_data(&m, 0).ok_or(PipeError::BadReply)?;
        let bytes = rest(total, first, Request::Chunk)?;
        cbor::decode(&bytes)
            .map(Some)
            .map_err(|_| PipeError::BadReply)
    }

    /// Writes `value` to the next stage.
    pub fn emit(value: &Value) -> Result<(), PipeError> {
        let bytes = cbor::encode(value);
        if bytes.len() > MAX_VALUE_BYTES {
            return Err(PipeError::Refused);
        }
        for request in emit_requests(&bytes) {
            let mut m = request.message();
            if sys::call(PIPE_SLOT, &mut m).map_err(PipeError::Sys)? != DATA {
                return Err(PipeError::Refused);
            }
        }
        Ok(())
    }

    /// Fetches a whole blob with `request(offset)` and decodes it.
    fn fetch(request: fn(usize) -> Request) -> Result<Option<Value>, PipeError> {
        let mut m = request(0).message();
        sys::call(PIPE_SLOT, &mut m).map_err(PipeError::Sys)?;
        let (total, first) = parse_data(&m, 0).ok_or(PipeError::BadReply)?;
        let bytes = rest(total, first, request)?;
        cbor::decode(&bytes)
            .map(Some)
            .map_err(|_| PipeError::BadReply)
    }

    /// Fetches the rest of a `total`-byte blob whose first chunk is `first`.
    fn rest(
        total: usize,
        first: Vec<u8>,
        request: fn(usize) -> Request,
    ) -> Result<Vec<u8>, PipeError> {
        let mut bytes = first;
        while bytes.len() < total {
            let mut m = request(bytes.len()).message();
            sys::call(PIPE_SLOT, &mut m).map_err(PipeError::Sys)?;
            match parse_data(&m, bytes.len()) {
                Some((t, chunk)) if t == total && !chunk.is_empty() => bytes.extend(chunk),
                _ => return Err(PipeError::BadReply),
            }
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    #[test]
    fn requests_round_trip() {
        let all = [
            Request::Args(0),
            Request::Args(80),
            Request::Next,
            Request::Chunk(40),
            Request::Emit {
                total: 5,
                offset: 0,
                bytes: b"hello".to_vec(),
            },
            Request::Emit {
                total: 40,
                offset: 32,
                bytes: vec![7; 8],
            },
        ];
        for r in all {
            assert_eq!(Request::parse(&r.message()), Some(r));
        }
        assert_eq!(Request::parse(&bare_reply(DATA)), None);
        // A chunk shorter than its words promise.
        let mut m = Request::Emit {
            total: 20,
            offset: 0,
            bytes: vec![1; 20],
        }
        .message();
        m.info = MessageInfo::new(3, 0).unwrap();
        assert_eq!(Request::parse(&m), None);
        // An offset past the total.
        let m = words_message(EMIT, &[4, 8], &[]);
        assert_eq!(Request::parse(&m), None);
    }

    #[test]
    fn data_replies_carry_any_value_in_chunks() {
        for len in [0, 1, 39, 40, 41, 200] {
            let value: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let mut got = Vec::new();
            loop {
                let (total, chunk) = parse_data(&data_reply(&value, got.len()), got.len()).unwrap();
                assert_eq!(total, len);
                if chunk.is_empty() {
                    break;
                }
                got.extend(chunk);
            }
            assert_eq!(got, value);
        }
        let mut m = data_reply(b"abc", 0);
        m.words[0] = (MAX_VALUE_BYTES + 1) as u64;
        assert_eq!(parse_data(&m, 0), None);
        assert_eq!(parse_data(&bare_reply(END), 0), None);
    }

    #[test]
    fn emitted_values_reassemble() {
        for len in [0, 1, 31, 32, 33, 100] {
            let value: Vec<u8> = (0..len).map(|i| (i * 7) as u8).collect();
            let mut a = Assembler::new();
            let mut done = None;
            for r in emit_requests(&value) {
                let Some(Request::Emit {
                    total,
                    offset,
                    bytes,
                }) = Request::parse(&r.message())
                else {
                    panic!("not an emit");
                };
                assert!(done.is_none());
                done = a.push(total, offset, &bytes).unwrap();
            }
            assert_eq!(done, Some(value));
        }
    }

    #[test]
    fn assembler_refuses_gaps_and_oversized_values() {
        let mut a = Assembler::new();
        assert_eq!(a.push(64, 0, &[0; 32]), Ok(None));
        assert_eq!(a.push(64, 40, &[0; 24]), Err(EmitError::OutOfOrder));
        assert_eq!(a.push(64, 32, &[0; 32]), Err(EmitError::OutOfOrder));
        assert_eq!(a.push(64, 0, &[0; 31]), Err(EmitError::OutOfOrder));
        assert_eq!(
            a.push(MAX_VALUE_BYTES + 1, 0, &[0; 32]),
            Err(EmitError::TooLong)
        );
        // A fresh value starts over after an error.
        assert_eq!(a.push(3, 0, b"abc"), Ok(Some(b"abc".to_vec())));
    }
}
