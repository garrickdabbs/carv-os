//! `blkd`, the CarvOS block device service (P4.1): the protocol its clients speak and the
//! bookkeeping it keeps per client, pure and unit-tested on the host. The driver is `main.rs`.
//!
//! `blkd` drives a virtio-blk disk through the PciDevice capability `svcmgr` gives it
//! (`pci=1af4:1042`, ADR-0006) and serves the endpoint `blk` (`serves=blk`). Data never travels
//! in messages: a client asks for a buffer with [`ATTACH`] and gets a capability to a 4 KiB
//! Frame that `blkd` maps too; [`READ`] and [`WRITE`] move up to [`MAX_SECTORS`] sectors between
//! the disk and the start of that frame. Clients are told apart by their badges (`svcmgr` gives
//! each run its own), so one client can never read or write through another's buffer.
//!
//! # Protocol
//!
//! Every request is a `call`; every reply is [`OK`] or [`ERROR`] (word 0: an [`Status`] code).
//!
//! | Label | Words | Reply |
//! |---|---|---|
//! | [`INFO`] | — | `OK`: capacity in sectors, sector size, [`MAX_SECTORS`], read-only (0/1) |
//! | [`ATTACH`] | — | `OK` carrying one capability: the client's buffer Frame (map it with `FRAME_MAP`) |
//! | [`READ`] | sector, count | `OK` once `count` sectors from `sector` are in the buffer |
//! | [`WRITE`] | sector, count | `OK` once the first `count` sectors of the buffer are on the disk |
//! | [`FLUSH`] | — | `OK` once earlier writes are durable |
//!
//! A client attaches once per run; attaching again returns the same buffer. `blkd` keeps
//! [`MAX_CLIENTS`] buffers and, when a new client needs one, takes the least recently used
//! client's back (its next `READ` or `WRITE` fails with [`Status::NotAttached`]; attaching again
//! gives it a fresh buffer).

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

use carv_abi::{Message, MessageInfo};

/// Request: the disk's geometry.
pub const INFO: u64 = 1;
/// Request: the client's buffer frame.
pub const ATTACH: u64 = 2;
/// Request: read sectors into the buffer.
pub const READ: u64 = 3;
/// Request: write sectors from the buffer.
pub const WRITE: u64 = 4;
/// Request: make earlier writes durable.
pub const FLUSH: u64 = 5;
/// Reply: done.
pub const OK: u64 = 0x100;
/// Reply: failed; word 0 is a [`Status`].
pub const ERROR: u64 = 0x101;

/// Bytes per sector.
pub const SECTOR_BYTES: u64 = 512;
/// Bytes of a client buffer (one frame).
pub const BUFFER_BYTES: u64 = 4096;
/// Most sectors one request moves: a buffer's worth.
pub const MAX_SECTORS: u64 = BUFFER_BYTES / SECTOR_BYTES;
/// Clients with a buffer at once.
pub const MAX_CLIENTS: usize = 16;

/// Why a request failed.
#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Unknown label or malformed words.
    BadRequest = 1,
    /// The sectors lie past the end of the disk, or the count is 0 or above [`MAX_SECTORS`].
    OutOfRange = 2,
    /// The client has no buffer (never attached, or its buffer went to another client).
    NotAttached = 3,
    /// The device reported an error.
    DeviceError = 4,
    /// The disk is read-only.
    ReadOnly = 5,
    /// `blkd` could not create a buffer.
    NoBuffer = 6,
}

impl Status {
    /// The status for a code, if it is one.
    pub const fn from_raw(raw: u64) -> Option<Self> {
        Some(match raw {
            1 => Self::BadRequest,
            2 => Self::OutOfRange,
            3 => Self::NotAttached,
            4 => Self::DeviceError,
            5 => Self::ReadOnly,
            6 => Self::NoBuffer,
            _ => return None,
        })
    }
}

/// A request as `blkd` understands it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// [`INFO`].
    Info,
    /// [`ATTACH`].
    Attach,
    /// [`READ`] `count` sectors from `sector`.
    Read {
        /// First sector.
        sector: u64,
        /// Sectors.
        count: u64,
    },
    /// [`WRITE`] `count` sectors at `sector`.
    Write {
        /// First sector.
        sector: u64,
        /// Sectors.
        count: u64,
    },
    /// [`FLUSH`].
    Flush,
}

impl Request {
    /// Decodes a received message (label and words).
    pub fn decode(message: &Message) -> Option<Self> {
        let words = message.info.words();
        let two = |m: &Message| (words >= 2).then(|| (m.words[0], m.words[1]));
        Some(match message.label {
            INFO => Self::Info,
            ATTACH => Self::Attach,
            READ => {
                let (sector, count) = two(message)?;
                Self::Read { sector, count }
            }
            WRITE => {
                let (sector, count) = two(message)?;
                Self::Write { sector, count }
            }
            FLUSH => Self::Flush,
            _ => return None,
        })
    }

    /// The message for this request.
    pub fn encode(&self) -> Message {
        let (label, words): (u64, &[u64]) = match *self {
            Self::Info => (INFO, &[]),
            Self::Attach => (ATTACH, &[]),
            Self::Read { sector, count } => (READ, &[sector, count]),
            Self::Write { sector, count } => (WRITE, &[sector, count]),
            Self::Flush => (FLUSH, &[]),
        };
        message(label, words)
    }

    /// Checks a [`Request::Read`]/[`Request::Write`] range against a disk of `capacity`
    /// sectors.
    pub fn check_range(sector: u64, count: u64, capacity: u64) -> Result<(), Status> {
        if count == 0 || count > MAX_SECTORS {
            return Err(Status::OutOfRange);
        }
        match sector.checked_add(count) {
            Some(end) if end <= capacity => Ok(()),
            _ => Err(Status::OutOfRange),
        }
    }
}

/// A message with `label` and `words` (at most six).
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

/// The disk's geometry, as [`INFO`] reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    /// Sectors on the disk.
    pub capacity: u64,
    /// Whether writes are refused.
    pub read_only: bool,
}

impl Info {
    /// The [`OK`] reply.
    pub fn encode(&self) -> Message {
        message(
            OK,
            &[
                self.capacity,
                SECTOR_BYTES,
                MAX_SECTORS,
                u64::from(self.read_only),
            ],
        )
    }

    /// Reads an [`INFO`] reply.
    pub fn decode(message: &Message) -> Result<Self, Status> {
        reply(message)?;
        if message.info.words() < 4 {
            return Err(Status::BadRequest);
        }
        Ok(Self {
            capacity: message.words[0],
            read_only: message.words[3] != 0,
        })
    }
}

/// `Ok` for an [`OK`] reply, the [`Status`] of an [`ERROR`] one.
pub fn reply(message: &Message) -> Result<(), Status> {
    match message.label {
        OK => Ok(()),
        ERROR => Err(Status::from_raw(message.words[0]).unwrap_or(Status::BadRequest)),
        _ => Err(Status::BadRequest),
    }
}

/// One client's buffer, as `blkd` keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Buffer {
    /// The client's badge.
    pub badge: u64,
    /// Which window (0 to [`MAX_CLIENTS`] − 1) the frame is mapped in.
    pub window: usize,
    /// `blkd`'s slot of the Frame capability.
    pub frame: u64,
    /// When it was last used (a request counter).
    pub used: u64,
}

/// What attaching a client means for the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attach {
    /// The client already has this buffer.
    Existing(Buffer),
    /// Make a buffer in this window (free).
    Fresh(usize),
    /// Take this buffer back from its client first, then make one in its window.
    Evict(Buffer),
}

/// `blkd`'s clients and their buffers.
#[derive(Clone, Debug, Default)]
pub struct Clients {
    buffers: [Option<Buffer>; MAX_CLIENTS],
    clock: u64,
}

impl Clients {
    /// An empty table.
    pub const fn new() -> Self {
        Self {
            buffers: [None; MAX_CLIENTS],
            clock: 0,
        }
    }

    /// The buffer of `badge`, marked as just used.
    pub fn lookup(&mut self, badge: u64) -> Option<Buffer> {
        self.clock += 1;
        let clock = self.clock;
        let b = self
            .buffers
            .iter_mut()
            .flatten()
            .find(|b| b.badge == badge)?;
        b.used = clock;
        Some(*b)
    }

    /// What to do for an [`ATTACH`] from `badge`.
    pub fn plan_attach(&mut self, badge: u64) -> Attach {
        if let Some(b) = self.lookup(badge) {
            return Attach::Existing(b);
        }
        if let Some(window) = self.buffers.iter().position(Option::is_none) {
            return Attach::Fresh(window);
        }
        let oldest = self
            .buffers
            .iter()
            .flatten()
            .min_by_key(|b| b.used)
            .copied()
            .expect("the table is full");
        Attach::Evict(oldest)
    }

    /// Forgets the buffer in `window` (after an eviction).
    pub fn remove(&mut self, window: usize) {
        self.buffers[window] = None;
    }

    /// Records `badge`'s new buffer in `window`.
    pub fn insert(&mut self, badge: u64, window: usize, frame: u64) -> Buffer {
        self.clock += 1;
        let b = Buffer {
            badge,
            window,
            frame,
            used: self.clock,
        };
        self.buffers[window] = Some(b);
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip_and_reject_short_messages() {
        for r in [
            Request::Info,
            Request::Attach,
            Request::Read {
                sector: 2048,
                count: 1,
            },
            Request::Write {
                sector: 7,
                count: 8,
            },
            Request::Flush,
        ] {
            assert_eq!(Request::decode(&r.encode()), Some(r));
        }
        assert_eq!(Request::decode(&message(READ, &[1])), None);
        assert_eq!(Request::decode(&message(99, &[])), None);
    }

    #[test]
    fn ranges_stay_on_the_disk_and_in_the_buffer() {
        assert_eq!(Request::check_range(0, 8, 8), Ok(()));
        assert_eq!(Request::check_range(1, 8, 8), Err(Status::OutOfRange));
        assert_eq!(Request::check_range(0, 0, 8), Err(Status::OutOfRange));
        assert_eq!(Request::check_range(0, 9, 100), Err(Status::OutOfRange));
        assert_eq!(
            Request::check_range(u64::MAX, 1, u64::MAX),
            Err(Status::OutOfRange)
        );
    }

    #[test]
    fn replies_carry_info_or_a_status() {
        let info = Info {
            capacity: 131_072,
            read_only: false,
        };
        assert_eq!(Info::decode(&info.encode()), Ok(info));
        assert_eq!(reply(&error(Status::NotAttached)), Err(Status::NotAttached));
        assert_eq!(
            Info::decode(&error(Status::DeviceError)),
            Err(Status::DeviceError)
        );
        assert_eq!(reply(&message(ERROR, &[77])), Err(Status::BadRequest));
        assert_eq!(reply(&message(OK, &[])), Ok(()));
    }

    #[test]
    fn clients_keep_their_buffer_and_the_least_recent_is_evicted() {
        let mut c = Clients::new();
        for badge in 1..=MAX_CLIENTS as u64 {
            let Attach::Fresh(w) = c.plan_attach(badge) else {
                panic!("room for client {badge}");
            };
            c.insert(badge, w, 100 + badge);
        }
        let Attach::Existing(b) = c.plan_attach(1) else {
            panic!("client 1 has a buffer");
        };
        assert_eq!((b.window, b.frame), (0, 101));
        // Client 1 was just used, so client 2 is the least recent.
        let Attach::Evict(old) = c.plan_attach(99) else {
            panic!("full");
        };
        assert_eq!(old.badge, 2);
        c.remove(old.window);
        assert_eq!(c.lookup(2), None);
        let fresh = c.insert(99, old.window, 500);
        assert_eq!(
            c.lookup(99),
            Some(Buffer {
                used: fresh.used + 1,
                ..fresh
            })
        );
    }
}
