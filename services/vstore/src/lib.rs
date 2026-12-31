//! `vstore`, the CarvOS versioned object store service (P5.5): its protocol and everything it
//! decides, pure and unit-tested on the host over a [`RamDevice`](carv_vstore_core::RamDevice).
//! The program (`main.rs`) adds the block device client for `blkd`, the clock from `timed`, the
//! shared buffers and the capability minting.
//!
//! `vstore` keeps one volume in format v1 (`carv-vstore-core`, `docs/vstore-format.md`) on the
//! disk `blkd` serves and serves the endpoint `vstore` (`serves=vstore mint`). There is no path
//! namespace outside it: a client holds **directory capabilities** — badged copies of the
//! endpoint — and every path it sends is resolved below the directory its capability names.
//!
//! # Capabilities and provenance
//!
//! - A capability `svcmgr` gives a service (`uses=vstore`) names the volume's root, with write
//!   access. Its badge is the service run's badge; `vstore` looks the badge up in `svcmgr`'s
//!   identity table (`svcmgr::identity`) to learn the principal (uid), budget, storage limit and
//!   BLAKE3 of the binary, so a client cannot claim to be anyone else.
//! - [`DERIVE`] makes a narrower capability: a subdirectory, optionally read-only. `vstore` mints
//!   it as a new badged copy of its endpoint (badge [`MINTED`] | run ≪ 32 | counter, never one of
//!   `svcmgr`'s) and replies with it; it can be passed on like any capability. Every `DERIVE`
//!   mints a new badge, and the badge keys the buffer and the transaction, so each caller gets
//!   a session of its own; holders of one capability passed on share them (as processes
//!   sharing a file descriptor share its offset), and a holder that wants its own derives a
//!   copy. A derived capability keeps the identity of the one it came from. Paths can only lead downwards
//!   (`.` and `..` are refused), so a subtree capability never reaches outside its directory,
//!   and no capability can remove, move or replace its own directory.
//! - [`DERIVE_FOR`] is `DERIVE` for someone else: the new capability acts for the principal,
//!   storage limit and program hash in the request. Only a service `svcmgr.conf` marks `login`
//!   may ask, through the capability `svcmgr` gave it: `authd`, once it has checked the
//!   user's password (P7.2, ADR-0011). What it derives cannot ask again. The request may name a
//!   time from which the capability is refused ([`Status::Expired`]), which whatever is derived
//!   from it inherits; [`EXTEND`] moves that time (P7.4, ADR-0013). So a grant ends whether or
//!   not its holder lets go of it.
//! - A capability names a directory, not a path: once a commit removes or renames that
//!   directory (or one above it), every capability minted for it is forgotten, with its open
//!   transaction, and its badge is refused from then on. Whatever takes the path later is a
//!   different directory it was never granted.
//! - Every commit records the principal, budget and program hash of the capability that made
//!   it: `log` shows who and what changed a path.
//!
//! # Transactions
//!
//! A change sent outside a transaction is committed at once. [`BEGIN`] opens a transaction for
//! the capability (a writable one): changes are kept in `vstore`'s memory (at most
//! [`MAX_STAGED_OPS`] changes and [`MAX_STAGED_BYTES`] of paths and data) and [`COMMIT`] applies
//! them all in one commit, or none if any fails. Reads always see the last commit, not changes
//! still staged. Two transactions do not lock each other out: each commit applies its changes
//! to the newest head, in order, and fails if they no longer apply; an [`APPEND`] adds to the
//! file as it is then, so it never drops what another commit appended meanwhile. When
//! [`MAX_TRANSACTIONS`] are open, a new one first takes the places of transactions whose
//! capability no longer works (a client run that ended, a revoked or expired capability).
//!
//! # Storage
//!
//! Each commit's newly allocated bytes are charged to its principal. When the identity sets a
//! storage limit, a commit fails with [`Status::OverQuota`] unless a conservative bound on what
//! it can allocate (its data rounded up to blocks, a chunk list, a tree for each directory on
//! its paths, the commit object) fits under the limit, so a charge stays within the limit
//! (deduplication only makes the real charge smaller; a directory tree larger than a block can
//! still add a little). The charges are recomputed from the retained history whenever the
//! volume is opened or garbage-collected: a principal is charged for the bytes its retained
//! commits brought in. Format v1 records no owner for data, so once GC drops the commit that
//! brought data in, that data is no one's charge, even while later commits still hold it: a
//! limit bounds what a principal wrote within the retention window (ADR-0009).
//!
//! # Protocol
//!
//! Every request is a `call`; every reply is [`OK`] or [`ERROR`] (word 0: a [`Status`] code).
//! Paths, file data, names and messages travel in the client's buffer (one 4 KiB frame per
//! capability, from [`ATTACH`]); a request's words give their lengths. Paths are relative to the
//! capability's directory, `""` or `"/"` naming the directory itself.
//!
//! | Label | Words | Buffer in | Reply words | Buffer out |
//! |---|---|---|---|---|
//! | [`INFO`] | — | — | principal, budget, writable (0/1), bytes charged, storage limit, free blocks | — |
//! | [`ATTACH`] | — | — | — (carries the buffer Frame) | — |
//! | [`STAT`] | path len | path | kind (1 file, 2 directory), size, mtime | — |
//! | [`READ`] | path len, offset | path | bytes read, file size | the bytes |
//! | [`WRITE`] | path len, data len, mode ([`REPLACE`]/[`APPEND`]) | path, data | — | — |
//! | [`MKDIR`] | path len | path | — | — |
//! | [`REMOVE`] | path len | path | — | — |
//! | [`RENAME`] | from len, to len | from, to | — | — |
//! | [`LIST`] | path len, first entry | path | entries returned, entries in all | [`ListRecord`]s |
//! | [`BEGIN`] | — | — | — | — |
//! | [`COMMIT`] | message len | message | new bytes, commit time | — |
//! | [`ABORT`] | — | — | — | — |
//! | [`LOG`] | path len, commits to skip | path | records returned, more (0/1) | [`LogRecord`]s |
//! | [`DERIVE`] | path len, rights ([`RIGHT_WRITE`], [`RIGHT_HISTORY`]) | path | — (carries the new capability) | — |
//! | [`DERIVE_FOR`] | path len, rights, principal, storage limit, expiry (Unix seconds, 0 = never) | path, program hash (32 bytes) | the new badge (carries the new capability) | — |
//! | [`EXTEND`] | badge, expiry (Unix seconds) | — | — | — |
//! | [`READ_AT`] | path len, offset, [`At`] how, time | path, commit ID¹ | bytes read, file size | the bytes |
//! | [`STAT_AT`] | path len, [`At`] how, time | path, commit ID¹ | kind, size, mtime | — |
//! | [`LIST_AT`] | path len, first entry, [`At`] how, time | path, commit ID¹ | entries returned, entries in all | [`ListRecord`]s |
//! | [`RESTORE`] | path len, [`At`] how, time | path, commit ID¹ | — | — |
//! | [`UNDO`] | path len | path | — | — |
//! | [`SNAPSHOT`] | name len, 0 take (of the head) / 1 delete | name | — | — |
//! | [`SNAPSHOTS`] | first snapshot | — | snapshots returned, snapshots in all | [`SnapshotRecord`]s |
//!
//! ¹ Only with [`At::Commit`]: the 32-byte ID right after the path.
//!
//! # History (P6.6)
//!
//! The `*_AT` requests read a path as of an older commit, chosen by [`At`]: a commit ID (from
//! [`LOG`]), the newest commit at or before a time, or the newest at or before some seconds ago
//! (`vstore` has the clock, its clients may not). [`RESTORE`] puts a path back to what it was
//! then and [`UNDO`] undoes the newest change to it; both are changes like any other (a new
//! forward commit, or staged in the open transaction), so they need a writable capability,
//! cannot replace the capability's own directory, and revoke capabilities for directories
//! they replace. A capability only reaches history from when it was granted ([`Cap`]'s
//! `history_after`): the commit that was newest then, and later ones; older commits are
//! [`Status::NotFound`] to it. [`RIGHT_HISTORY`] makes a derived capability keep the history
//! its parent reaches instead (the shell, holding the volume's root, gives its programs the
//! history of the working directory this way). Snapshots name commits of the whole volume, so
//! [`SNAPSHOT`] and [`SNAPSHOTS`] need a capability for the volume's root that reaches its
//! whole history; [`SNAPSHOT`] also needs it to be writable.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

extern crate alloc;

#[cfg(test)]
extern crate std;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use carv_abi::{Message, MessageInfo};
use carv_vstore_core::format::MAX_MESSAGE;
use carv_vstore_core::{
    BlockDevice, CommitMeta, EntryKind, Error, Id, Metadata, Store, Transaction, parse_path,
};
use svcmgr::identity::Identity;

/// Request: what the capability is and whom it charges.
pub const INFO: u64 = 1;
/// Request: the capability's buffer frame.
pub const ATTACH: u64 = 2;
/// Request: a path's metadata.
pub const STAT: u64 = 3;
/// Request: bytes of a file.
pub const READ: u64 = 4;
/// Request: create, replace or extend a file.
pub const WRITE: u64 = 5;
/// Request: create a directory.
pub const MKDIR: u64 = 6;
/// Request: remove a file or an empty directory.
pub const REMOVE: u64 = 7;
/// Request: move a file or directory.
pub const RENAME: u64 = 8;
/// Request: a directory's entries.
pub const LIST: u64 = 9;
/// Request: open a transaction.
pub const BEGIN: u64 = 10;
/// Request: commit the open transaction.
pub const COMMIT: u64 = 11;
/// Request: drop the open transaction.
pub const ABORT: u64 = 12;
/// Request: the commits that changed a path, newest first.
pub const LOG: u64 = 13;
/// Request: a narrower capability.
pub const DERIVE: u64 = 14;
/// Request: bytes of a file as of an older commit (P6.6).
pub const READ_AT: u64 = 15;
/// Request: a path's metadata as of an older commit.
pub const STAT_AT: u64 = 16;
/// Request: a directory's entries as of an older commit.
pub const LIST_AT: u64 = 17;
/// Request: put a path back to what it was at an older commit.
pub const RESTORE: u64 = 18;
/// Request: undo the newest change to a path.
pub const UNDO: u64 = 19;
/// Request: take or delete a named snapshot of the volume.
pub const SNAPSHOT: u64 = 20;
/// Request: the volume's snapshots.
pub const SNAPSHOTS: u64 = 21;
/// Request: a narrower capability that acts for a given user ([`DERIVE`] by a `login` service,
/// P7.2).
pub const DERIVE_FOR: u64 = 22;
/// Request: move the expiry of a capability [`DERIVE_FOR`] made with one (P7.4).
pub const EXTEND: u64 = 23;
/// Reply: done.
pub const OK: u64 = 0x100;
/// Reply: failed; word 0 is a [`Status`].
pub const ERROR: u64 = 0x101;

/// [`WRITE`] mode: the data becomes the whole file.
pub const REPLACE: u64 = 0;
/// [`WRITE`] mode: the data is added to the end of the file (created if missing).
pub const APPEND: u64 = 1;
/// [`DERIVE`] right: the new capability may change things.
pub const RIGHT_WRITE: u64 = 1;
/// [`DERIVE`] right: the new capability reaches the history its parent reaches, instead of
/// starting at the newest commit (P6.6).
pub const RIGHT_HISTORY: u64 = 2;
/// [`SNAPSHOT`]: take a snapshot of the head.
pub const SNAPSHOT_TAKE: u64 = 0;
/// [`SNAPSHOT`]: delete the snapshot.
pub const SNAPSHOT_DELETE: u64 = 1;

/// Which older commit a `*_AT` request or [`RESTORE`] means (its "how" word; the next word is
/// the time).
#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum At {
    /// The commit whose 32-byte ID follows the path in the buffer.
    Commit = 0,
    /// The newest commit made at or before the time word (Unix seconds).
    Before = 1,
    /// The newest commit made at or before the time word's seconds ago.
    Ago = 2,
}

impl At {
    /// The selector for a code, if it is one.
    pub const fn from_raw(raw: u64) -> Option<Self> {
        Some(match raw {
            0 => Self::Commit,
            1 => Self::Before,
            2 => Self::Ago,
            _ => return None,
        })
    }
}

/// Bytes of a capability's buffer (one frame).
pub const BUFFER_BYTES: usize = 4096;
/// Bytes of paths and file data one transaction may stage.
pub const MAX_STAGED_BYTES: usize = 1 << 20;
/// Changes one transaction may stage.
pub const MAX_STAGED_OPS: usize = 1024;
/// Transactions open at once (across all capabilities).
pub const MAX_TRANSACTIONS: usize = 8;
/// Capabilities one run of `vstore` mints: each keeps a slot of its CSpace for good.
pub const MAX_MINTED: usize = 768;
/// The badge bit of capabilities `vstore` mints; `svcmgr`'s badges are small counters.
pub const MINTED: u64 = 1 << 63;
/// Commits between garbage collections.
pub const GC_EVERY: u32 = 64;

/// Why a request failed.
#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Unknown label or malformed words.
    BadRequest = 1,
    /// The capability has no buffer yet ([`ATTACH`] first).
    NotAttached = 2,
    /// The badge names no capability (`svcmgr` never issued it, or `vstore` restarted since it
    /// was minted).
    UnknownCapability = 3,
    /// The capability is read-only.
    ReadOnly = 4,
    /// A path component does not exist.
    NotFound = 5,
    /// The target already exists.
    AlreadyExists = 6,
    /// A component that must be a directory is a file.
    NotADirectory = 7,
    /// The operation needs a file but found a directory.
    IsADirectory = 8,
    /// A directory to remove still has entries.
    NotEmpty = 9,
    /// A path is malformed, too deep, leads upwards, or a rename would move a directory into
    /// itself or move the root.
    InvalidPath = 10,
    /// A file, directory, message or staged transaction is too large, or the volume holds as
    /// many snapshots as it can.
    TooLarge = 11,
    /// The volume is full.
    NoSpace = 12,
    /// The change would take the principal past its storage limit.
    OverQuota = 13,
    /// [`COMMIT`] or [`ABORT`] without an open transaction.
    NoTransaction = 14,
    /// [`BEGIN`] while a transaction is open.
    TransactionOpen = 15,
    /// Too many transactions are open, or too many capabilities were minted.
    Busy = 16,
    /// The disk failed or the volume is damaged.
    IoError = 17,
    /// The request needs a capability for the volume's root that reaches its whole history
    /// ([`SNAPSHOT`], [`SNAPSHOTS`]), or one of a `login` service ([`DERIVE_FOR`],
    /// [`EXTEND`]).
    NotPermitted = 18,
    /// The capability was granted for a time that is over ([`DERIVE_FOR`]).
    Expired = 19,
}

impl Status {
    /// The status for a code, if it is one.
    pub const fn from_raw(raw: u64) -> Option<Self> {
        Some(match raw {
            1 => Self::BadRequest,
            2 => Self::NotAttached,
            3 => Self::UnknownCapability,
            4 => Self::ReadOnly,
            5 => Self::NotFound,
            6 => Self::AlreadyExists,
            7 => Self::NotADirectory,
            8 => Self::IsADirectory,
            9 => Self::NotEmpty,
            10 => Self::InvalidPath,
            11 => Self::TooLarge,
            12 => Self::NoSpace,
            13 => Self::OverQuota,
            14 => Self::NoTransaction,
            15 => Self::TransactionOpen,
            16 => Self::Busy,
            17 => Self::IoError,
            18 => Self::NotPermitted,
            19 => Self::Expired,
            _ => return None,
        })
    }
}

impl From<Error> for Status {
    fn from(e: Error) -> Self {
        match e {
            Error::NotFound => Self::NotFound,
            Error::AlreadyExists => Self::AlreadyExists,
            Error::NotADirectory => Self::NotADirectory,
            Error::IsADirectory => Self::IsADirectory,
            Error::NotEmpty => Self::NotEmpty,
            Error::InvalidName | Error::PathTooDeep | Error::InvalidRename => Self::InvalidPath,
            Error::DirectoryFull
            | Error::FileTooLarge
            | Error::TooLong
            | Error::TooManySnapshots => Self::TooLarge,
            Error::NoSpace => Self::NoSpace,
            Error::OverLimit => Self::OverQuota,
            Error::Device(_)
            | Error::NotAVolume
            | Error::Corrupt(_)
            | Error::DeviceTooSmall
            | Error::Poisoned => Self::IoError,
        }
    }
}

/// The names at the top of the volume for the startup line (`home, system`): sorted, at most
/// eight, then `…`; `nothing` for an empty volume.
pub fn describe_top(mut names: Vec<String>) -> String {
    const SHOWN: usize = 8;
    if names.is_empty() {
        return String::from("nothing");
    }
    names.sort();
    let more = names.len() > SHOWN;
    names.truncate(SHOWN);
    let mut text = names.join(", ");
    if more {
        text.push_str(", …");
    }
    text
}

/// A message with `label` and `words`.
pub fn message(label: u64, words: &[u64]) -> Message {
    let mut m = Message {
        label,
        info: MessageInfo::new(words.len(), 0).expect("at most six words"),
        ..Message::default()
    };
    m.words[..words.len()].copy_from_slice(words);
    m
}

/// An [`ERROR`] reply.
pub fn error(status: Status) -> Message {
    message(ERROR, &[status as u64])
}

/// Checks a reply: `Ok` for [`OK`], the status for [`ERROR`].
pub fn reply(message: &Message) -> Result<(), Status> {
    match message.label {
        OK => Ok(()),
        ERROR if message.info.words() >= 1 => {
            Err(Status::from_raw(message.words[0]).unwrap_or(Status::BadRequest))
        }
        _ => Err(Status::BadRequest),
    }
}

/// One [`LIST`] entry in the buffer: kind (1 file, 2 directory) and name length bytes, six zero
/// bytes, size and mtime (little-endian), then the name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListRecord {
    /// File or directory.
    pub kind: EntryKind,
    /// Size in bytes (0 for a directory).
    pub size: u64,
    /// Last change, Unix seconds.
    pub mtime: i64,
    /// The name.
    pub name: String,
}

/// Bytes of a [`ListRecord`] before its name.
pub const LIST_HEADER_BYTES: usize = 24;

impl ListRecord {
    /// Appends the record to `out` if it fits in `room` bytes; returns whether it did.
    pub fn encode(&self, out: &mut Vec<u8>, room: usize) -> bool {
        let name = self.name.as_bytes();
        if name.len() > u8::MAX as usize || out.len() + LIST_HEADER_BYTES + name.len() > room {
            return false;
        }
        out.push(kind_code(self.kind) as u8);
        out.push(name.len() as u8);
        out.extend_from_slice(&[0; 6]);
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&self.mtime.to_le_bytes());
        out.extend_from_slice(name);
        true
    }

    /// Decodes the records a [`LIST`] reply put in the buffer.
    pub fn decode_all(mut bytes: &[u8], count: usize) -> Option<Vec<Self>> {
        let mut out = Vec::new();
        for _ in 0..count {
            let header = bytes.get(..LIST_HEADER_BYTES)?;
            let kind = match header[0] {
                1 => EntryKind::File,
                2 => EntryKind::Dir,
                _ => return None,
            };
            let len = header[1] as usize;
            let size = u64::from_le_bytes(header[8..16].try_into().ok()?);
            let mtime = i64::from_le_bytes(header[16..24].try_into().ok()?);
            let name = bytes.get(LIST_HEADER_BYTES..LIST_HEADER_BYTES + len)?;
            out.push(Self {
                kind,
                size,
                mtime,
                name: String::from(core::str::from_utf8(name).ok()?),
            });
            bytes = &bytes[LIST_HEADER_BYTES + len..];
        }
        Some(out)
    }
}

/// One [`LOG`] entry in the buffer, [`LOG_RECORD_BYTES`] long: commit ID, program hash, then
/// time, principal, budget, new bytes, the path's kind after the commit (0 removed, 1 file,
/// 2 directory) and its size, each a little-endian `u64`/`i64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogRecord {
    /// The commit's ID.
    pub commit: [u8; 32],
    /// BLAKE3 of the program that made it.
    pub program: [u8; 32],
    /// When, Unix seconds.
    pub time: i64,
    /// Who (uid).
    pub principal: u64,
    /// The budget charged.
    pub budget: u64,
    /// Bytes it newly allocated.
    pub new_bytes: u64,
    /// The path's kind after it: 0 removed, 1 file, 2 directory.
    pub kind: u64,
    /// The path's size after it.
    pub size: u64,
}

/// Bytes of a [`LogRecord`].
pub const LOG_RECORD_BYTES: usize = 112;

impl LogRecord {
    /// The record's bytes.
    pub fn encode(&self) -> [u8; LOG_RECORD_BYTES] {
        let mut out = [0; LOG_RECORD_BYTES];
        out[..32].copy_from_slice(&self.commit);
        out[32..64].copy_from_slice(&self.program);
        let words = [
            self.time as u64,
            self.principal,
            self.budget,
            self.new_bytes,
            self.kind,
            self.size,
        ];
        for (i, w) in words.into_iter().enumerate() {
            out[64 + i * 8..72 + i * 8].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    /// Decodes a record.
    pub fn decode(bytes: &[u8; LOG_RECORD_BYTES]) -> Self {
        let word = |i: usize| {
            let mut w = [0; 8];
            w.copy_from_slice(&bytes[64 + i * 8..72 + i * 8]);
            u64::from_le_bytes(w)
        };
        let mut commit = [0; 32];
        commit.copy_from_slice(&bytes[..32]);
        let mut program = [0; 32];
        program.copy_from_slice(&bytes[32..64]);
        Self {
            commit,
            program,
            time: word(0) as i64,
            principal: word(1),
            budget: word(2),
            new_bytes: word(3),
            kind: word(4),
            size: word(5),
        }
    }
}

/// One [`SNAPSHOTS`] entry in the buffer: the commit ID, the time it was taken (little-endian
/// `i64`), the name's length (one byte), then the name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotRecord {
    /// The commit it names.
    pub commit: [u8; 32],
    /// When it was taken, Unix seconds.
    pub time: i64,
    /// Its name.
    pub name: String,
}

/// Bytes of a [`SnapshotRecord`] before its name.
pub const SNAPSHOT_HEADER_BYTES: usize = 41;

impl SnapshotRecord {
    /// Appends the record to `out` if it fits in `room` bytes; returns whether it did.
    pub fn encode(&self, out: &mut Vec<u8>, room: usize) -> bool {
        let name = self.name.as_bytes();
        if name.len() > u8::MAX as usize || out.len() + SNAPSHOT_HEADER_BYTES + name.len() > room {
            return false;
        }
        out.extend_from_slice(&self.commit);
        out.extend_from_slice(&self.time.to_le_bytes());
        out.push(name.len() as u8);
        out.extend_from_slice(name);
        true
    }

    /// Decodes the records a [`SNAPSHOTS`] reply put in the buffer.
    pub fn decode_all(mut bytes: &[u8], count: usize) -> Option<Vec<Self>> {
        let mut out = Vec::new();
        for _ in 0..count {
            let header = bytes.get(..SNAPSHOT_HEADER_BYTES)?;
            let mut commit = [0; 32];
            commit.copy_from_slice(&header[..32]);
            let time = i64::from_le_bytes(header[32..40].try_into().ok()?);
            let len = header[40] as usize;
            let name = bytes.get(SNAPSHOT_HEADER_BYTES..SNAPSHOT_HEADER_BYTES + len)?;
            out.push(Self {
                commit,
                time,
                name: String::from(core::str::from_utf8(name).ok()?),
            });
            bytes = &bytes[SNAPSHOT_HEADER_BYTES + len..];
        }
        Some(out)
    }
}

fn kind_code(kind: EntryKind) -> u64 {
    match kind {
        EntryKind::File => 1,
        EntryKind::Dir => 2,
    }
}

/// Where `vstore` learns who a badge `svcmgr` issued belongs to.
pub trait Identities {
    /// The identity of `badge`, if `svcmgr` issued it to a running service.
    fn lookup(&self, badge: u64) -> Option<Identity>;
}

impl<F: Fn(u64) -> Option<Identity>> Identities for F {
    fn lookup(&self, badge: u64) -> Option<Identity> {
        self(badge)
    }
}

/// What a capability lets its holder do, and for whom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cap {
    /// Its directory, as path components from the volume root.
    pub root: Vec<String>,
    /// Whether it may change things.
    pub writable: bool,
    /// Whom it acts for: principal, budget, storage limit and program.
    pub identity: Identity,
    /// [`LOG`] lists only commits after this time (that of the newest commit when it was
    /// minted), so a capability never shows what its path held before it was granted, say a
    /// directory renamed away and replaced. `None` for one `svcmgr` granted (the whole volume).
    pub history_after: Option<i64>,
    /// The time (Unix seconds) from which it is refused, if it was granted for a while.
    pub expires: Option<i64>,
}

impl Cap {
    fn expired(&self, now: i64) -> bool {
        self.expires.is_some_and(|t| now >= t)
    }
}

/// One staged change of a transaction, with absolute paths.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Op {
    Write(String, Vec<u8>),
    Append(String, Vec<u8>),
    Mkdir(String),
    Remove(String),
    Rename(String, String),
    /// Put the path back to what it was at the commit (P6.6).
    Restore(String, Id),
}

impl Op {
    fn apply<D: BlockDevice>(&self, tx: &mut Transaction<'_, D>) -> carv_vstore_core::Result<()> {
        match self {
            Op::Write(p, data) => tx.write_file(p, data),
            Op::Append(p, data) => tx.append_file(p, data),
            Op::Mkdir(p) => tx.mkdir(p),
            Op::Remove(p) => tx.remove(p),
            Op::Rename(a, b) => tx.rename(a, b),
            Op::Restore(p, id) => tx.restore(p, id),
        }
    }

    /// Bytes it keeps in memory while staged: its paths and data.
    fn staged_bytes(&self) -> usize {
        match self {
            Op::Write(p, d) | Op::Append(p, d) => p.len() + d.len(),
            Op::Mkdir(p) | Op::Remove(p) | Op::Restore(p, _) => p.len(),
            Op::Rename(a, b) => a.len() + b.len(),
        }
    }

    /// The paths whose directory (and everything below) it may take away or replace.
    fn moved(&self) -> &[String] {
        match self {
            // A restore replaces whatever directory is there with the old one (or nothing).
            Op::Remove(p) | Op::Restore(p, _) => core::slice::from_ref(p),
            // Renaming a path to itself changes nothing (the store treats it as a no-op).
            Op::Rename(a, b) if a != b => core::slice::from_ref(a),
            _ => &[],
        }
    }
}

/// Whether `path` is `dir` or lies below it.
fn at_or_below(path: &[String], dir: &str) -> bool {
    let dir: Vec<&str> = dir.split('/').filter(|c| !c.is_empty()).collect();
    path.len() >= dir.len() && path.iter().zip(&dir).all(|(a, b)| a == b)
}

#[derive(Default)]
struct Staged {
    ops: Vec<Op>,
    bytes: usize,
}

/// What [`Vstore::handle`] wants the program to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Send this reply.
    Reply(Message),
    /// [`ATTACH`] from a known capability: give it its buffer.
    Attach,
    /// [`DERIVE`]: mint a capability with `badge` and reply carrying it. If minting fails,
    /// call [`Vstore::forget`] and reply [`Status::Busy`].
    Mint {
        /// The new capability's badge.
        badge: u64,
    },
}

/// The service's state: the volume, minted capabilities, open transactions and storage charges.
pub struct Vstore<D: BlockDevice> {
    store: Store<D>,
    run: u64,
    minted: BTreeMap<u64, Cap>,
    next_minted: u64,
    staged: BTreeMap<u64, Staged>,
    /// Bytes charged per principal.
    charged: BTreeMap<u64, u64>,
    commits_since_gc: u32,
    /// When garbage was last collected.
    last_gc: i64,
    /// The charges may count collected history: a recount after a collection failed.
    stale: bool,
}

impl<D: BlockDevice> Vstore<D> {
    /// Serves `store`; `run` (the service's run number, from 1, never repeated while its
    /// clients' capabilities live) goes into every minted badge so a capability minted by an
    /// earlier run is never mistaken for a new one. Collects garbage at `now`, then counts
    /// every principal's charge; fails if the charges cannot be counted, since serving with
    /// them at zero would lift every storage limit.
    pub fn new(store: Store<D>, run: u64, now: i64) -> Result<Self, Error> {
        let mut v = Self {
            store,
            run: run & 0x7fff_ffff,
            minted: BTreeMap::new(),
            next_minted: 1,
            staged: BTreeMap::new(),
            charged: BTreeMap::new(),
            commits_since_gc: 0,
            last_gc: now,
            stale: false,
        };
        // A failed collection only keeps old commits a while longer.
        let _ = v.store.gc(now);
        v.recount()?;
        Ok(v)
    }

    /// The volume.
    pub fn store(&mut self) -> &mut Store<D> {
        &mut self.store
    }

    /// Bytes charged to `principal`.
    pub fn charged(&self, principal: u64) -> u64 {
        self.charged.get(&principal).copied().unwrap_or(0)
    }

    /// Recomputes every principal's charge from the retained history: the bytes its retained
    /// commits newly allocated. Only replaced if the whole history could be read.
    fn recount(&mut self) -> carv_vstore_core::Result<()> {
        let mut charged = BTreeMap::new();
        let mut ptr = self.store.head();
        let mut commit = self.store.head_commit().clone();
        // Grafts could make a loop on a damaged volume; history is never longer than this.
        for _ in 0..1_000_000 {
            *charged.entry(commit.principal).or_insert(0) += commit.new_bytes;
            match self.store.effective_parent(&ptr, &commit) {
                Some(p) => (ptr, commit) = self.store.commit(&p.id)?,
                None => break,
            }
        }
        self.charged = charged;
        Ok(())
    }

    /// Forgets a capability whose minting failed.
    pub fn forget(&mut self, badge: u64) {
        self.minted.remove(&badge);
    }

    /// The capability `badge` names.
    pub fn cap(&self, badge: u64, ids: &impl Identities) -> Option<Cap> {
        if badge & MINTED != 0 {
            return self.minted.get(&badge).cloned();
        }
        ids.lookup(badge).map(|identity| Cap {
            root: Vec::new(),
            writable: true,
            identity,
            history_after: None,
            expires: None,
        })
    }

    /// Whether `badge` names a capability with an expiry, so that every request through it
    /// needs the time.
    pub fn expires(&self, badge: u64) -> bool {
        self.minted.get(&badge).is_some_and(|c| c.expires.is_some())
    }

    /// Handles one request from `badge`. `buffer` holds the capability's buffer contents (the
    /// program copies them in and back out); `now` is the wall-clock time for commits.
    pub fn handle(
        &mut self,
        badge: u64,
        ids: &impl Identities,
        request: &Message,
        buffer: &mut [u8; BUFFER_BYTES],
        now: i64,
    ) -> Outcome {
        let Some(cap) = self.cap(badge, ids) else {
            return Outcome::Reply(error(Status::UnknownCapability));
        };
        if cap.expired(now) {
            // What it had staged can never be committed: free its place.
            self.staged.remove(&badge);
            return Outcome::Reply(error(Status::Expired));
        }
        match self.dispatch(badge, &cap, ids, request, buffer, now) {
            Ok(outcome) => outcome,
            Err(status) => Outcome::Reply(error(status)),
        }
    }

    fn dispatch(
        &mut self,
        badge: u64,
        cap: &Cap,
        ids: &impl Identities,
        request: &Message,
        buffer: &mut [u8; BUFFER_BYTES],
        now: i64,
    ) -> Result<Outcome, Status> {
        let n = request.info.words();
        let w = |i: usize| -> Result<u64, Status> {
            if i < n {
                Ok(request.words[i])
            } else {
                Err(Status::BadRequest)
            }
        };
        let ok = |words: &[u64]| Ok(Outcome::Reply(message(OK, words)));
        match request.label {
            INFO => ok(&[
                cap.identity.principal,
                cap.identity.budget,
                u64::from(cap.writable),
                self.charged(cap.identity.principal),
                cap.identity.storage_bytes,
                self.store.free_blocks(),
            ]),
            ATTACH => Ok(Outcome::Attach),
            STAT => {
                let path = resolve(cap, text(buffer, 0, w(0)?)?)?;
                let m = self.store.stat(&path)?;
                ok(&[kind_code(m.kind), m.size, m.mtime as u64])
            }
            READ => {
                let path = resolve(cap, text(buffer, 0, w(0)?)?)?;
                let (data, size) = self.store.read_range(&path, w(1)?, BUFFER_BYTES)?;
                buffer[..data.len()].copy_from_slice(&data);
                ok(&[data.len() as u64, size])
            }
            WRITE => {
                let path_len = w(0)?;
                let data_len = w(1)?;
                let path = resolve_below(cap, text(buffer, 0, path_len)?)?;
                let data = bytes(buffer, path_len, data_len)?.to_vec();
                let op = match w(2)? {
                    REPLACE => Op::Write(path, data),
                    APPEND => Op::Append(path, data),
                    _ => return Err(Status::BadRequest),
                };
                self.change(badge, cap, now, op)?;
                ok(&[])
            }
            MKDIR | REMOVE => {
                let path = resolve_below(cap, text(buffer, 0, w(0)?)?)?;
                let op = if request.label == MKDIR {
                    Op::Mkdir(path)
                } else {
                    Op::Remove(path)
                };
                self.change(badge, cap, now, op)?;
                ok(&[])
            }
            RENAME => {
                let (a, b) = (w(0)?, w(1)?);
                let from = resolve_below(cap, text(buffer, 0, a)?)?;
                let to = resolve_below(cap, text(buffer, a, b)?)?;
                self.change(badge, cap, now, Op::Rename(from, to))?;
                ok(&[])
            }
            LIST => {
                let path = resolve(cap, text(buffer, 0, w(0)?)?)?;
                let first = usize::try_from(w(1)?).unwrap_or(usize::MAX);
                let entries = self.store.list(&path)?;
                let mut out = Vec::new();
                let mut count = 0;
                for e in entries.iter().skip(first) {
                    let record = ListRecord {
                        kind: e.meta.kind,
                        size: e.meta.size,
                        mtime: e.meta.mtime,
                        name: e.name.clone(),
                    };
                    if !record.encode(&mut out, BUFFER_BYTES) {
                        break;
                    }
                    count += 1;
                }
                buffer[..out.len()].copy_from_slice(&out);
                ok(&[count, entries.len() as u64])
            }
            BEGIN => {
                if !cap.writable {
                    return Err(Status::ReadOnly);
                }
                if self.staged.contains_key(&badge) {
                    return Err(Status::TransactionOpen);
                }
                if self.staged.len() >= MAX_TRANSACTIONS {
                    // Transactions of capabilities that no longer exist (a client run that
                    // ended, a capability revoked by a rename) can never be committed.
                    let dead: Vec<u64> = self
                        .staged
                        .keys()
                        .copied()
                        .filter(|b| self.cap(*b, ids).is_none_or(|c| c.expired(now)))
                        .collect();
                    for b in dead {
                        self.staged.remove(&b);
                    }
                }
                if self.staged.len() >= MAX_TRANSACTIONS {
                    return Err(Status::Busy);
                }
                self.staged.insert(badge, Staged::default());
                ok(&[])
            }
            COMMIT => {
                if !cap.writable {
                    return Err(Status::ReadOnly);
                }
                let msg = text(buffer, 0, w(0)?)?;
                if msg.len() > MAX_MESSAGE {
                    return Err(Status::TooLarge);
                }
                let msg = String::from(msg);
                let staged = self.staged.remove(&badge).ok_or(Status::NoTransaction)?;
                let new_bytes = self.commit(cap, &staged, msg, now)?;
                ok(&[new_bytes, now as u64])
            }
            ABORT => {
                self.staged.remove(&badge).ok_or(Status::NoTransaction)?;
                ok(&[])
            }
            LOG => {
                let path = resolve(cap, text(buffer, 0, w(0)?)?)?;
                let skip = usize::try_from(w(1)?).unwrap_or(usize::MAX);
                let per_call = BUFFER_BYTES / LOG_RECORD_BYTES;
                // One more than fits says whether there are more.
                let entries = self
                    .store
                    .log_page(&path, skip, per_call + 1, cap.history_after)?;
                let mut count = 0;
                for (i, e) in entries.iter().take(per_call).enumerate() {
                    let (kind, size) = match e.meta {
                        Some(Metadata { kind, size, .. }) => (kind_code(kind), size),
                        None => (0, 0),
                    };
                    let record = LogRecord {
                        commit: e.commit.id.0,
                        program: e.info.program,
                        time: e.info.time,
                        principal: e.info.principal,
                        budget: e.info.budget,
                        new_bytes: e.info.new_bytes,
                        kind,
                        size,
                    };
                    buffer[i * LOG_RECORD_BYTES..(i + 1) * LOG_RECORD_BYTES]
                        .copy_from_slice(&record.encode());
                    count += 1;
                }
                let more = entries.len() > per_call;
                ok(&[count, u64::from(more)])
            }
            DERIVE | DERIVE_FOR => {
                let len = w(0)?;
                let rel = text(buffer, 0, len)?;
                let rights = w(1)?;
                let mut expires = cap.expires;
                let identity = if request.label == DERIVE_FOR {
                    // Never through a minted capability, whoever it was derived from: that one
                    // can be passed on.
                    if badge & MINTED != 0 || !cap.identity.login {
                        return Err(Status::NotPermitted);
                    }
                    let principal = w(2)?;
                    if principal == 0 {
                        // The system itself is not a user who can log in.
                        return Err(Status::BadRequest);
                    }
                    expires = match w(4)? {
                        0 => None,
                        t => Some(i64::try_from(t).map_err(|_| Status::BadRequest)?),
                    };
                    let program = bytes(buffer, len, 32)?;
                    Identity {
                        principal,
                        storage_bytes: w(3)?,
                        program: program.try_into().map_err(|_| Status::BadRequest)?,
                        login: false,
                        ..cap.identity
                    }
                } else {
                    Identity {
                        login: false,
                        ..cap.identity
                    }
                };
                if rights & !(RIGHT_WRITE | RIGHT_HISTORY) != 0 {
                    return Err(Status::BadRequest);
                }
                let writable = rights & RIGHT_WRITE != 0;
                if writable && !cap.writable {
                    return Err(Status::ReadOnly);
                }
                let root = join(cap, rel)?;
                let path = path_string(&root);
                if self.store.stat(&path)?.kind != EntryKind::Dir {
                    return Err(Status::NotADirectory);
                }
                // Always a new badge, even for a directory, rights and identity minted before:
                // the badge also keys the buffer and the transaction, so each DERIVE gives its
                // caller a session of its own.
                let new = Cap {
                    root,
                    writable,
                    identity,
                    history_after: if rights & RIGHT_HISTORY != 0 {
                        cap.history_after
                    } else {
                        cap.history_after.max(Some(self.store.head_commit().time))
                    },
                    expires,
                };
                // Counted over the run, not over the live ones: a revoked capability still
                // keeps its slot.
                if self.next_minted > MAX_MINTED as u64 {
                    return Err(Status::Busy);
                }
                let badge = MINTED | (self.run << 32) | self.next_minted;
                self.next_minted += 1;
                self.minted.insert(badge, new);
                Ok(Outcome::Mint { badge })
            }
            EXTEND => {
                if badge & MINTED != 0 || !cap.identity.login {
                    return Err(Status::NotPermitted);
                }
                let until = i64::try_from(w(1)?).map_err(|_| Status::BadRequest)?;
                let target = self
                    .minted
                    .get_mut(&w(0)?)
                    .ok_or(Status::UnknownCapability)?;
                match &mut target.expires {
                    Some(t) => *t = until,
                    // One made to last (a home directory) stays that way.
                    None => return Err(Status::BadRequest),
                }
                ok(&[])
            }
            READ_AT => {
                let len = w(0)?;
                let path = resolve(cap, text(buffer, 0, len)?)?;
                let id = self.at(cap, buffer, len, w(2)?, w(3)?, now)?;
                let data = self.store.read_at(&path, &id)?;
                let offset = usize::try_from(w(1)?).unwrap_or(usize::MAX).min(data.len());
                let n = (data.len() - offset).min(BUFFER_BYTES);
                buffer[..n].copy_from_slice(&data[offset..offset + n]);
                ok(&[n as u64, data.len() as u64])
            }
            STAT_AT => {
                let len = w(0)?;
                let path = resolve(cap, text(buffer, 0, len)?)?;
                let id = self.at(cap, buffer, len, w(1)?, w(2)?, now)?;
                let m = self.store.stat_at(&path, &id)?;
                ok(&[kind_code(m.kind), m.size, m.mtime as u64])
            }
            LIST_AT => {
                let len = w(0)?;
                let path = resolve(cap, text(buffer, 0, len)?)?;
                let id = self.at(cap, buffer, len, w(2)?, w(3)?, now)?;
                let first = usize::try_from(w(1)?).unwrap_or(usize::MAX);
                let entries = self.store.list_at(&path, &id)?;
                let mut out = Vec::new();
                let mut count = 0;
                for e in entries.iter().skip(first) {
                    let record = ListRecord {
                        kind: e.meta.kind,
                        size: e.meta.size,
                        mtime: e.meta.mtime,
                        name: e.name.clone(),
                    };
                    if !record.encode(&mut out, BUFFER_BYTES) {
                        break;
                    }
                    count += 1;
                }
                buffer[..out.len()].copy_from_slice(&out);
                ok(&[count, entries.len() as u64])
            }
            RESTORE => {
                let len = w(0)?;
                let path = resolve_below(cap, text(buffer, 0, len)?)?;
                let id = self.at(cap, buffer, len, w(1)?, w(2)?, now)?;
                self.change(badge, cap, now, Op::Restore(path, id))?;
                ok(&[])
            }
            UNDO => {
                let path = resolve_below(cap, text(buffer, 0, w(0)?)?)?;
                if !cap.writable {
                    return Err(Status::ReadOnly);
                }
                // The newest change this capability can see, and the state before it, which is
                // the floor commit at the oldest and so within its reach.
                let last = self
                    .store
                    .log_page(&path, 0, 1, cap.history_after)?
                    .pop()
                    .ok_or(Status::NotFound)?;
                let before = self
                    .store
                    .effective_parent(&last.commit, &last.info)
                    .ok_or(Status::NotFound)?;
                self.change(badge, cap, now, Op::Restore(path, before.id))?;
                ok(&[])
            }
            SNAPSHOT => {
                if !cap.root.is_empty() || cap.history_after.is_some() {
                    return Err(Status::NotPermitted);
                }
                if !cap.writable {
                    return Err(Status::ReadOnly);
                }
                let name = text(buffer, 0, w(0)?)?;
                match w(1)? {
                    SNAPSHOT_TAKE => self.store.snapshot(name, None, now)?,
                    SNAPSHOT_DELETE => self.store.delete_snapshot(name, now)?,
                    _ => return Err(Status::BadRequest),
                }
                ok(&[])
            }
            SNAPSHOTS => {
                if !cap.root.is_empty() || cap.history_after.is_some() {
                    return Err(Status::NotPermitted);
                }
                let first = usize::try_from(w(0)?).unwrap_or(usize::MAX);
                let snapshots = &self.store.refs().snapshots;
                let mut out = Vec::new();
                let mut count = 0;
                for s in snapshots.iter().skip(first) {
                    let record = SnapshotRecord {
                        commit: s.commit.id.0,
                        time: s.time,
                        name: s.name.clone(),
                    };
                    if !record.encode(&mut out, BUFFER_BYTES) {
                        break;
                    }
                    count += 1;
                }
                let total = snapshots.len() as u64;
                buffer[..out.len()].copy_from_slice(&out);
                ok(&[count, total])
            }
            _ => Err(Status::BadRequest),
        }
    }

    /// The older commit a request names ([`At`], with the commit ID at `id_at` in the buffer
    /// for [`At::Commit`]), if `cap` reaches it: a retained commit no older than the newest one
    /// made when `cap` was granted.
    fn at(
        &mut self,
        cap: &Cap,
        buffer: &[u8; BUFFER_BYTES],
        id_at: u64,
        how: u64,
        time: u64,
        now: i64,
    ) -> Result<Id, Status> {
        let (ptr, commit) = match At::from_raw(how).ok_or(Status::BadRequest)? {
            At::Commit => {
                let mut id = [0; 32];
                id.copy_from_slice(bytes(buffer, id_at, 32)?);
                self.store.commit(&Id(id))?
            }
            at => {
                let time = time as i64;
                let before = if at == At::Ago {
                    now.saturating_sub(time)
                } else {
                    time
                };
                let p = self.store.commit_before(before)?.ok_or(Status::NotFound)?;
                self.store.commit(&p.id)?
            }
        };
        if let Some(floor) = cap.history_after
            && commit.time <= floor
        {
            // Only the commit that was newest when the capability was granted is in reach.
            let newest = self.store.commit_before(floor)?;
            if newest.map(|p| p.id) != Some(ptr.id) {
                return Err(Status::NotFound);
            }
        }
        Ok(ptr.id)
    }

    /// Stages a change in the capability's transaction, or commits it at once if none is open.
    fn change(&mut self, badge: u64, cap: &Cap, now: i64, op: Op) -> Result<(), Status> {
        if !cap.writable {
            return Err(Status::ReadOnly);
        }
        match self.staged.get_mut(&badge) {
            Some(staged) => stage(staged, op),
            None => {
                let mut staged = Staged::default();
                stage(&mut staged, op)?;
                self.commit(cap, &staged, String::new(), now).map(|_| ())
            }
        }
    }

    /// Applies `staged` as one commit made by `cap`; returns the bytes it newly allocated.
    fn commit(
        &mut self,
        cap: &Cap,
        staged: &Staged,
        message: String,
        now: i64,
    ) -> Result<u64, Status> {
        let id = cap.identity;
        if self.stale && self.recount().is_ok() {
            self.stale = false;
        }
        let meta = CommitMeta {
            principal: id.principal,
            program: id.program,
            budget: id.budget,
            message,
        };
        // The room left under the storage limit; the store refuses (`OverLimit`), before
        // publishing anything, a commit whose exact new bytes would not fit.
        let room = |v: &Self| {
            if id.storage_bytes == 0 {
                u64::MAX
            } else {
                id.storage_bytes.saturating_sub(v.charged(id.principal))
            }
        };
        let mut result = self.apply(staged, &meta, now, room(self));
        // Commits past retention may have expired since the last collection; collecting gives
        // their bytes back. For the limit at most once a second, which is as fine as retention
        // goes, so a client at its limit cannot make every request a collection.
        let worth_collecting = |v: &Self, r: &carv_vstore_core::Result<()>| match r {
            Err(Error::NoSpace) => true,
            Err(Error::OverLimit) => now > v.last_gc,
            _ => false,
        };
        if worth_collecting(self, &result) {
            let before = room(self);
            // Worth another try only if collecting freed space or gave this principal room.
            if self.collect(now) && (result == Err(Error::NoSpace) || room(self) > before) {
                result = self.apply(staged, &meta, now, room(self));
            }
        }
        result?;
        let new_bytes = self.store.head_commit().new_bytes;
        *self.charged.entry(id.principal).or_insert(0) += new_bytes;
        self.revoke_moved(staged);
        self.commits_since_gc += 1;
        if self.commits_since_gc >= GC_EVERY {
            self.collect(now);
        }
        Ok(new_bytes)
    }

    /// Collects garbage at `now` and counts the charges again; whether it collected.
    fn collect(&mut self, now: i64) -> bool {
        self.commits_since_gc = 0;
        self.last_gc = now;
        if self.store.gc(now).is_err() {
            return false;
        }
        // If the count fails the old charges stay, which only errs towards refusing, and the
        // next commit counts again.
        self.stale = self.recount().is_err();
        true
    }

    /// Forgets every minted capability whose directory a committed change removed or moved
    /// away (or that lies below one), with its open transaction: a capability names a
    /// directory, and whatever later takes that path is another directory it was never
    /// granted. Their badges are refused from then on.
    fn revoke_moved(&mut self, staged: &Staged) {
        let moved: Vec<&String> = staged.ops.iter().flat_map(Op::moved).collect();
        if moved.is_empty() {
            return;
        }
        let gone: Vec<u64> = self
            .minted
            .iter()
            .filter(|(_, c)| moved.iter().any(|p| at_or_below(&c.root, p)))
            .map(|(b, _)| *b)
            .collect();
        for b in gone {
            self.minted.remove(&b);
            self.staged.remove(&b);
        }
    }

    fn apply(
        &mut self,
        staged: &Staged,
        meta: &CommitMeta,
        now: i64,
        max_new_bytes: u64,
    ) -> carv_vstore_core::Result<()> {
        let mut tx = self.store.begin(now)?;
        for op in &staged.ops {
            op.apply(&mut tx)?;
        }
        tx.commit_within(meta, max_new_bytes).map(|_| ())
    }
}

/// Adds `op` to a transaction, within [`MAX_STAGED_BYTES`] of paths and data and
/// [`MAX_STAGED_OPS`] changes.
fn stage(staged: &mut Staged, op: Op) -> Result<(), Status> {
    let bytes = staged.bytes + op.staged_bytes();
    if bytes > MAX_STAGED_BYTES || staged.ops.len() >= MAX_STAGED_OPS {
        return Err(Status::TooLarge);
    }
    staged.bytes = bytes;
    staged.ops.push(op);
    Ok(())
}

/// `len` bytes of the buffer from `at`.
fn bytes(buffer: &[u8; BUFFER_BYTES], at: u64, len: u64) -> Result<&[u8], Status> {
    let start = usize::try_from(at).map_err(|_| Status::BadRequest)?;
    let len = usize::try_from(len).map_err(|_| Status::BadRequest)?;
    let end = start.checked_add(len).ok_or(Status::BadRequest)?;
    buffer.get(start..end).ok_or(Status::BadRequest)
}

/// `len` bytes of the buffer from `at`, as UTF-8.
fn text(buffer: &[u8; BUFFER_BYTES], at: u64, len: u64) -> Result<&str, Status> {
    core::str::from_utf8(bytes(buffer, at, len)?).map_err(|_| Status::InvalidPath)
}

/// The components of `rel` below `cap`'s directory.
fn join(cap: &Cap, rel: &str) -> Result<Vec<String>, Status> {
    let comps = parse_path(rel)?;
    let mut out = cap.root.clone();
    out.extend(comps.into_iter().map(String::from));
    if out.len() > carv_vstore_core::MAX_PATH_DEPTH {
        return Err(Status::InvalidPath);
    }
    Ok(out)
}

fn path_string(comps: &[String]) -> String {
    let mut s = String::from("/");
    s.push_str(&comps.join("/"));
    s
}

/// Like [`resolve`], but refuses the capability's directory itself: a capability can change
/// what is below its directory, never remove, move or replace the directory.
fn resolve_below(cap: &Cap, rel: &str) -> Result<String, Status> {
    if parse_path(rel)?.is_empty() {
        return Err(Status::InvalidPath);
    }
    resolve(cap, rel)
}

/// The absolute path `rel` names below `cap`'s directory.
pub fn resolve(cap: &Cap, rel: &str) -> Result<String, Status> {
    join(cap, rel).map(|c| path_string(&c))
}

#[cfg(test)]
mod tests;
