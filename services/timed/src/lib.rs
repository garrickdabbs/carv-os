//! `timed`, the CarvOS wall-clock time service (P4.4): the protocol its clients speak, pure and
//! unit-tested on the host. The service is `main.rs`; clock decoding is `carv-rtc`.
//!
//! `timed` reads the CMOS real-time clock through the IoPort capability `svcmgr` gives it
//! (`ports=0x70:2`, ADR-0005) and serves the endpoint `time` (`serves=time`). It reads the clock
//! afresh for every request, so it holds no state that could drift.
//!
//! # Protocol
//!
//! Every request is a `call`; every reply is [`OK`] or [`ERROR`] (word 0: a [`Status`] code).
//!
//! | Label | Words | Reply |
//! |---|---|---|
//! | [`NOW`] | — | `OK`: seconds since 1970-01-01 00:00:00 UTC (two's complement) |

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

use carv_abi::{Message, MessageInfo};

/// Request: the current time.
pub const NOW: u64 = 1;
/// Reply: done.
pub const OK: u64 = 0x100;
/// Reply: failed; word 0 is a [`Status`].
pub const ERROR: u64 = 0x101;

/// Why a request failed.
#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Unknown label or unexpected words.
    BadRequest = 1,
    /// The clock could not be read consistently, or holds no valid date.
    ClockError = 2,
}

impl Status {
    /// The status for a code, if it is one.
    pub const fn from_raw(raw: u64) -> Option<Self> {
        Some(match raw {
            1 => Self::BadRequest,
            2 => Self::ClockError,
            _ => return None,
        })
    }
}

/// A message with `label` and `words`.
pub fn message(label: u64, words: &[u64]) -> Message {
    let mut m = Message {
        label,
        ..Message::default()
    };
    m.words[..words.len()].copy_from_slice(words);
    m.info = MessageInfo::new(words.len(), 0).expect("at most six words");
    m
}

/// A [`NOW`] request.
pub fn request() -> Message {
    message(NOW, &[])
}

/// Whether a received message is a valid [`NOW`] request.
pub fn is_request(m: &Message) -> bool {
    m.label == NOW && m.info.words() == 0 && m.info.caps() == 0
}

/// The [`OK`] reply for `unix_seconds`.
pub fn reply(unix_seconds: i64) -> Message {
    message(OK, &[unix_seconds as u64])
}

/// An [`ERROR`] reply.
pub fn error(status: Status) -> Message {
    message(ERROR, &[status as u64])
}

/// The seconds a reply carries.
pub fn decode_reply(m: &Message) -> Result<i64, Status> {
    match m.label {
        OK if m.info.words() == 1 => Ok(m.words[0] as i64),
        ERROR => Err(Status::from_raw(m.words[0]).unwrap_or(Status::BadRequest)),
        _ => Err(Status::BadRequest),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_replies_round_trip() {
        assert!(is_request(&request()));
        assert!(!is_request(&message(NOW, &[1])));
        assert!(!is_request(&message(2, &[])));
        for s in [0, 1_797_425_107, -1] {
            assert_eq!(decode_reply(&reply(s)), Ok(s));
        }
        assert_eq!(
            decode_reply(&error(Status::ClockError)),
            Err(Status::ClockError)
        );
        assert_eq!(decode_reply(&message(OK, &[])), Err(Status::BadRequest));
    }
}
