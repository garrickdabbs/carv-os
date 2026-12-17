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
//!   `svcmgr`'s) and replies with it; it can be passed on like any capability. A derived
//!   capability keeps the identity of the one it came from. Paths can only lead downwards
//!   (`.` and `..` are refused), so a subtree capability never reaches outside its directory.
//! - Every commit records the principal, budget and program hash of the capability that made
//!   it: `log` shows who and what changed a path.
//!
//! # Transactions
//!
//! A change sent outside a transaction is committed at once. [`BEGIN`] opens a transaction for
//! the capability: changes are kept in `vstore`'s memory (at most [`MAX_STAGED_BYTES`] of file
//! data) and [`COMMIT`] applies them all in one commit, or none if any fails. Reads always see
//! the last commit, not changes still staged. Two transactions do not lock each other out: each
//! commit applies its changes to the newest head, and fails if they no longer apply.
//!
//! # Storage
//!
//! Each commit's newly allocated bytes are charged to its principal; when the identity sets a
//! storage limit, a change whose file data would take the principal past it fails with
//! [`Status::OverQuota`]. The charges are recomputed from the retained history whenever the
//! volume is opened or garbage-collected, so they always mean "bytes the retained history holds
//! because of this principal". The limit is checked against file data before a commit; the
//! commit's own metadata (its trees and the commit object) can take a charge a few blocks past
//! it.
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
//! | [`DERIVE`] | path len, rights ([`RIGHT_WRITE`]) | path | — (carries the new capability) | — |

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

/// Bytes of a capability's buffer (one frame).
pub const BUFFER_BYTES: usize = 4096;
/// File data one transaction may stage.
pub const MAX_STAGED_BYTES: usize = 1 << 20;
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
    /// A file, directory, message or staged transaction is too large.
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
    /// [`APPEND`] to a path an earlier change in the transaction moved or removed (commit first).
    Conflict = 18,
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
            18 => Self::Conflict,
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
            Error::DirectoryFull | Error::FileTooLarge | Error::TooLong => Self::TooLarge,
            Error::NoSpace => Self::NoSpace,
            Error::Device(_)
            | Error::NotAVolume
            | Error::Corrupt(_)
            | Error::DeviceTooSmall
            | Error::TooManySnapshots
            | Error::Poisoned => Self::IoError,
        }
    }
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
}

/// One staged change of a transaction, with absolute paths.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Op {
    Write(String, Vec<u8>),
    Mkdir(String),
    Remove(String),
    Rename(String, String),
}

impl Op {
    fn touches(&self, path: &str) -> bool {
        let related = |p: &str| {
            p == path
                || path.strip_prefix(p).is_some_and(|r| r.starts_with('/'))
                || p.strip_prefix(path).is_some_and(|r| r.starts_with('/'))
        };
        match self {
            Op::Write(p, _) | Op::Mkdir(p) | Op::Remove(p) => related(p),
            Op::Rename(a, b) => related(a) || related(b),
        }
    }

    fn apply<D: BlockDevice>(&self, tx: &mut Transaction<'_, D>) -> carv_vstore_core::Result<()> {
        match self {
            Op::Write(p, data) => tx.write_file(p, data),
            Op::Mkdir(p) => tx.mkdir(p),
            Op::Remove(p) => tx.remove(p),
            Op::Rename(a, b) => tx.rename(a, b),
        }
    }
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
    /// [`DERIVE`]: reply carrying the capability minted with `badge`; `fresh` when it must be
    /// minted now, false when an identical one was minted before (reuse its copy). If minting
    /// fails, call [`Vstore::forget`] and reply [`Status::Busy`].
    Mint {
        /// The new capability's badge.
        badge: u64,
        /// Whether it is new.
        fresh: bool,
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
    /// The last file read whole: head commit, path and bytes, so reading a file in pieces
    /// reads it from the disk once.
    read_cache: Option<(Id, String, Vec<u8>)>,
}

impl<D: BlockDevice> Vstore<D> {
    /// Serves `store`; `run` (the service's run number, from 1) goes into every minted badge so
    /// a capability minted by an earlier run is never mistaken for a new one.
    pub fn new(store: Store<D>, run: u64, now: i64) -> Self {
        let mut v = Self {
            store,
            run: run & 0x7fff_ffff,
            minted: BTreeMap::new(),
            next_minted: 1,
            staged: BTreeMap::new(),
            charged: BTreeMap::new(),
            commits_since_gc: 0,
            read_cache: None,
        };
        // Errors here only leave old commits in place or charges at zero; requests report
        // device trouble themselves.
        let _ = v.store.gc(now);
        let _ = v.recount();
        v
    }

    /// The volume.
    pub fn store(&mut self) -> &mut Store<D> {
        &mut self.store
    }

    /// Bytes charged to `principal`.
    pub fn charged(&self, principal: u64) -> u64 {
        self.charged.get(&principal).copied().unwrap_or(0)
    }

    /// Recomputes every principal's charge from the retained history.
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
        })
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
        match self.dispatch(badge, &cap, request, buffer, now) {
            Ok(outcome) => outcome,
            Err(status) => Outcome::Reply(error(status)),
        }
    }

    fn dispatch(
        &mut self,
        badge: u64,
        cap: &Cap,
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
                let offset = w(1)?;
                let (count, size) = self.read(&path, offset, buffer)?;
                ok(&[count as u64, size])
            }
            WRITE => {
                let path_len = w(0)?;
                let data_len = w(1)?;
                let mode = w(2)?;
                let path = resolve(cap, text(buffer, 0, path_len)?)?;
                let data = bytes(buffer, path_len, data_len)?.to_vec();
                let append = match mode {
                    REPLACE => false,
                    APPEND => true,
                    _ => return Err(Status::BadRequest),
                };
                self.change(badge, cap, now, ChangeOp::Write(path, data, append))?;
                ok(&[])
            }
            MKDIR | REMOVE => {
                let path = resolve_below(cap, text(buffer, 0, w(0)?)?)?;
                let op = if request.label == MKDIR {
                    Op::Mkdir(path)
                } else {
                    Op::Remove(path)
                };
                self.change(badge, cap, now, ChangeOp::Plain(op))?;
                ok(&[])
            }
            RENAME => {
                let (a, b) = (w(0)?, w(1)?);
                let from = resolve_below(cap, text(buffer, 0, a)?)?;
                let to = resolve_below(cap, text(buffer, a, b)?)?;
                self.change(badge, cap, now, ChangeOp::Plain(Op::Rename(from, to)))?;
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
                if self.staged.contains_key(&badge) {
                    return Err(Status::TransactionOpen);
                }
                if self.staged.len() >= MAX_TRANSACTIONS {
                    return Err(Status::Busy);
                }
                self.staged.insert(badge, Staged::default());
                ok(&[])
            }
            COMMIT => {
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
                let want = skip.saturating_add(per_call + 1);
                let entries = self.store.log(&path, want)?;
                let mut count = 0;
                for (i, e) in entries.iter().skip(skip).take(per_call).enumerate() {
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
                let more = entries.len() > skip.saturating_add(per_call);
                ok(&[count, u64::from(more)])
            }
            DERIVE => {
                let rel = text(buffer, 0, w(0)?)?;
                let rights = w(1)?;
                if rights & !RIGHT_WRITE != 0 {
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
                let new = Cap {
                    root,
                    writable,
                    identity: cap.identity,
                };
                if let Some((&badge, _)) = self.minted.iter().find(|(_, c)| **c == new) {
                    return Ok(Outcome::Mint {
                        badge,
                        fresh: false,
                    });
                }
                if self.minted.len() >= MAX_MINTED || self.next_minted > u64::from(u32::MAX) {
                    return Err(Status::Busy);
                }
                let badge = MINTED | (self.run << 32) | self.next_minted;
                self.next_minted += 1;
                self.minted.insert(badge, new);
                Ok(Outcome::Mint { badge, fresh: true })
            }
            _ => Err(Status::BadRequest),
        }
    }

    /// Copies up to a buffer of `path` from `offset` into `buffer`; returns the count and the
    /// file's size.
    fn read(
        &mut self,
        path: &str,
        offset: u64,
        buffer: &mut [u8; BUFFER_BYTES],
    ) -> Result<(usize, u64), Status> {
        let head = self.store.head().id;
        let cached = matches!(&self.read_cache, Some((h, p, _)) if *h == head && p == path);
        if !cached {
            self.read_cache = None;
            let data = self.store.read_file(path)?;
            self.read_cache = Some((head, String::from(path), data));
        }
        let data = &self.read_cache.as_ref().expect("filled above").2;
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(data.len());
        let count = (data.len() - start).min(BUFFER_BYTES);
        buffer[..count].copy_from_slice(&data[start..start + count]);
        Ok((count, data.len() as u64))
    }

    /// Stages a change in the capability's transaction, or commits it at once if none is open.
    fn change(&mut self, badge: u64, cap: &Cap, now: i64, op: ChangeOp) -> Result<(), Status> {
        if !cap.writable {
            return Err(Status::ReadOnly);
        }
        match self.staged.remove(&badge) {
            Some(mut staged) => {
                let result = self.stage(&mut staged, op);
                self.staged.insert(badge, staged);
                result
            }
            None => {
                let mut staged = Staged::default();
                self.stage(&mut staged, op)?;
                self.commit(cap, &staged, String::new(), now).map(|_| ())
            }
        }
    }

    fn stage(&mut self, staged: &mut Staged, op: ChangeOp) -> Result<(), Status> {
        let op = match op {
            ChangeOp::Plain(op) => op,
            ChangeOp::Write(path, data, false) => Op::Write(path, data),
            ChangeOp::Write(path, data, true) => {
                // Extend the file as the transaction left it: the last change if that wrote
                // this file, else the last commit if nothing staged touched the path.
                if let Some(Op::Write(p, staged_data)) = staged.ops.last_mut()
                    && *p == path
                {
                    if staged.bytes + data.len() > MAX_STAGED_BYTES {
                        return Err(Status::TooLarge);
                    }
                    staged_data.extend_from_slice(&data);
                    staged.bytes += data.len();
                    return Ok(());
                }
                if staged.ops.iter().any(|o| o.touches(&path)) {
                    return Err(Status::Conflict);
                }
                let mut base = match self.store.read_file(&path) {
                    Ok(b) => b,
                    Err(Error::NotFound) => Vec::new(),
                    Err(e) => return Err(e.into()),
                };
                base.extend_from_slice(&data);
                Op::Write(path, base)
            }
        };
        let add = match &op {
            Op::Write(_, d) => d.len(),
            _ => 0,
        };
        if staged.bytes + add > MAX_STAGED_BYTES {
            return Err(Status::TooLarge);
        }
        staged.bytes += add;
        staged.ops.push(op);
        Ok(())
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
        if id.storage_bytes != 0
            && self
                .charged(id.principal)
                .saturating_add(staged.bytes as u64)
                > id.storage_bytes
        {
            return Err(Status::OverQuota);
        }
        let meta = CommitMeta {
            principal: id.principal,
            program: id.program,
            budget: id.budget,
            message,
        };
        let mut result = self.apply(staged, &meta, now);
        if result == Err(Error::NoSpace) && self.store.gc(now).is_ok() {
            let _ = self.recount();
            result = self.apply(staged, &meta, now);
        }
        result?;
        let new_bytes = self.store.head_commit().new_bytes;
        *self.charged.entry(id.principal).or_insert(0) += new_bytes;
        self.commits_since_gc += 1;
        if self.commits_since_gc >= GC_EVERY {
            self.commits_since_gc = 0;
            if self.store.gc(now).is_ok() {
                let _ = self.recount();
            }
        }
        Ok(new_bytes)
    }

    fn apply(
        &mut self,
        staged: &Staged,
        meta: &CommitMeta,
        now: i64,
    ) -> carv_vstore_core::Result<()> {
        let mut tx = self.store.begin(now)?;
        for op in &staged.ops {
            op.apply(&mut tx)?;
        }
        tx.commit(meta).map(|_| ())
    }
}

/// A change as a request asks for it, before staging.
enum ChangeOp {
    Plain(Op),
    /// Path, data, append.
    Write(String, Vec<u8>, bool),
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
