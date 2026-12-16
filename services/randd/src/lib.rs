//! `randd`, the CarvOS random number service (P4.3): the protocol its clients speak, pure and
//! unit-tested on the host. The driver is `main.rs`.
//!
//! `randd` drives a virtio-rng device through the PciDevice capability `svcmgr` gives it
//! (`pci=1af4:1044`, ADR-0006) and serves the endpoint `rand` (`serves=rand`). Each request is
//! answered with fresh bytes from the device; `randd` keeps no pool, so no two clients ever see
//! the same bytes. Later phases use it for Argon2 salts (P7) and TCP initial sequence numbers
//! (P8).
//!
//! # Protocol
//!
//! Every request is a `call`; every reply is [`OK`] or [`ERROR`] (word 0: a [`Status`] code).
//!
//! | Label | Words | Reply |
//! |---|---|---|
//! | [`GET`] | count (1 to [`MAX_BYTES`]) | `OK` with the bytes packed little-endian into ⌈count / 8⌉ words |

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

use carv_abi::{MESSAGE_WORDS, Message, MessageInfo};

/// Request: random bytes.
pub const GET: u64 = 1;
/// Reply: done.
pub const OK: u64 = 0x100;
/// Reply: failed; word 0 is a [`Status`].
pub const ERROR: u64 = 0x101;
/// Most bytes one request returns: a message's words.
pub const MAX_BYTES: usize = MESSAGE_WORDS * 8;

/// Why a request failed.
#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Unknown label, or a count of 0 or above [`MAX_BYTES`].
    BadRequest = 1,
    /// The device failed or returned nothing.
    DeviceError = 2,
}

impl Status {
    /// The status for a code, if it is one.
    pub const fn from_raw(raw: u64) -> Option<Self> {
        Some(match raw {
            1 => Self::BadRequest,
            2 => Self::DeviceError,
            _ => return None,
        })
    }
}

/// A [`GET`] request for `count` bytes.
pub fn request(count: usize) -> Message {
    message(GET, &[count as u64])
}

/// The byte count of a received [`GET`] request, if it is a valid one.
pub fn decode_request(m: &Message) -> Option<usize> {
    if m.label != GET || m.info.words() != 1 || m.info.caps() != 0 {
        return None;
    }
    let count = usize::try_from(m.words[0]).ok()?;
    (1..=MAX_BYTES).contains(&count).then_some(count)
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

/// An [`ERROR`] reply.
pub fn error(status: Status) -> Message {
    message(ERROR, &[status as u64])
}

/// The [`OK`] reply carrying `bytes` (at most [`MAX_BYTES`]).
pub fn reply_with(bytes: &[u8]) -> Message {
    let mut words = [0u64; MESSAGE_WORDS];
    for (word, chunk) in words.iter_mut().zip(bytes.chunks(8)) {
        let mut b = [0u8; 8];
        b[..chunk.len()].copy_from_slice(chunk);
        *word = u64::from_le_bytes(b);
    }
    message(OK, &words[..bytes.len().div_ceil(8)])
}

/// Unpacks a reply into `out` (as many bytes as were asked for).
pub fn unpack(reply: &Message, out: &mut [u8]) -> Result<(), Status> {
    match reply.label {
        OK => {}
        ERROR => return Err(Status::from_raw(reply.words[0]).unwrap_or(Status::BadRequest)),
        _ => return Err(Status::BadRequest),
    }
    if out.len() > MAX_BYTES || reply.info.words() < out.len().div_ceil(8) {
        return Err(Status::BadRequest);
    }
    for (chunk, word) in out.chunks_mut(8).zip(reply.words.iter()) {
        chunk.copy_from_slice(&word.to_le_bytes()[..chunk.len()]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_checked() {
        assert_eq!(decode_request(&request(1)), Some(1));
        assert_eq!(decode_request(&request(MAX_BYTES)), Some(MAX_BYTES));
        assert_eq!(decode_request(&request(0)), None);
        assert_eq!(decode_request(&request(MAX_BYTES + 1)), None);
        assert_eq!(decode_request(&message(GET, &[])), None);
        assert_eq!(decode_request(&message(7, &[8])), None);
    }

    #[test]
    fn bytes_round_trip_through_a_reply() {
        let bytes: [u8; 45] = core::array::from_fn(|i| (i * 37 + 11) as u8);
        for len in [1, 7, 8, 9, 45] {
            let reply = reply_with(&bytes[..len]);
            assert_eq!(reply.info.words(), len.div_ceil(8));
            let mut out = [0u8; 45];
            unpack(&reply, &mut out[..len]).unwrap();
            assert_eq!(&out[..len], &bytes[..len]);
        }
        let mut out = [0u8; 16];
        assert_eq!(
            unpack(&reply_with(&[1; 8]), &mut out),
            Err(Status::BadRequest)
        );
        assert_eq!(
            unpack(&error(Status::DeviceError), &mut out),
            Err(Status::DeviceError)
        );
    }
}
