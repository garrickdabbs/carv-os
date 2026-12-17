//! The bytes on disk: pointers, object IDs, the five object kinds and the superblock, exactly as
//! `docs/vstore-format.md` (version 1) lays them out. Decoders are strict: anything but the
//! canonical encoding is [`Error::Corrupt`], so that equal content always hashes equal.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::error::{Error, Result};

/// Bytes in a block (format §3).
pub const BLOCK_SIZE: usize = 4096;
/// Largest object payload (format §6).
pub const MAX_PAYLOAD: usize = 65_536;
/// Bytes of file data in each chunk but the last (format §6.1).
pub const CHUNK_SIZE: usize = MAX_PAYLOAD;
/// Bytes of an encoded pointer (format §4).
pub const POINTER_BYTES: usize = 48;
/// Most chunks a [`ChunkList`] can hold.
pub const MAX_CHUNKS: usize = (MAX_PAYLOAD - 4) / POINTER_BYTES;
/// Largest file version 1 can store.
pub const MAX_FILE_SIZE: u64 = (MAX_CHUNKS * CHUNK_SIZE) as u64;
/// Longest name in a directory.
pub const MAX_NAME: usize = 255;
/// Most components in a path.
pub const MAX_PATH_DEPTH: usize = 64;
/// Longest commit message.
pub const MAX_MESSAGE: usize = 1024;
/// Longest snapshot name.
pub const MAX_SNAPSHOT_NAME: usize = 64;
/// Most snapshots a volume keeps, so that the `Refs` object, with the grafts GC needs to keep
/// every snapshot and the head, always fits in one object (format §12).
pub const MAX_SNAPSHOTS: usize = 256;
/// Block of superblock slot A.
pub const SUPERBLOCK_A: u64 = 0;
/// Block of superblock slot B (byte offset 1 MiB).
pub const SUPERBLOCK_B: u64 = 256;
/// Smallest volume, in blocks.
pub const MIN_BLOCKS: u64 = 512;
/// Superblock magic.
pub const MAGIC: [u8; 8] = *b"CARVVSTR";
/// The format version this crate reads and writes.
pub const VERSION: u32 = 1;
/// Default `keep_all_secs`: every commit younger than 7 days is kept.
pub const DEFAULT_KEEP_ALL_SECS: u64 = 7 * 86_400;
/// Default `keep_daily_secs`: one commit per day is kept until it is 90 days old.
pub const DEFAULT_KEEP_DAILY_SECS: u64 = 90 * 86_400;

/// Bytes of a tree entry before its name.
const ENTRY_FIXED: usize = 1 + 1 + 2 + 8 + 8 + POINTER_BYTES;
const SUPERBLOCK_CHECKED: usize = BLOCK_SIZE - 32;

/// An object ID: BLAKE3 over kind, length and the payload with embedded block numbers zeroed.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Id(pub [u8; 32]);

impl fmt::Debug for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Id({self})")
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

/// The kind of an object (format §6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// File bytes.
    Blob = 1,
    /// The blobs of a file larger than one chunk.
    ChunkList = 2,
    /// A directory.
    Tree = 3,
    /// One version of the volume.
    Commit = 4,
    /// Snapshots, retention policy and grafts.
    Refs = 5,
}

impl Kind {
    fn from_u8(v: u8) -> Option<Kind> {
        Some(match v {
            1 => Kind::Blob,
            2 => Kind::ChunkList,
            3 => Kind::Tree,
            4 => Kind::Commit,
            5 => Kind::Refs,
            _ => return None,
        })
    }
}

/// Where an object is and what it is (format §4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pointer {
    /// The object's ID.
    pub id: Id,
    /// First block of its payload; 0 when `len` is 0.
    pub block: u64,
    /// Payload length in bytes.
    pub len: u32,
    /// Object kind.
    pub kind: Kind,
}

impl Pointer {
    /// Blocks the payload occupies.
    pub fn blocks(&self) -> u64 {
        u64::from(self.len).div_ceil(BLOCK_SIZE as u64)
    }

    fn encode(p: Option<&Pointer>, out: &mut Vec<u8>, view: View) {
        match p {
            None => out.extend_from_slice(&[0; POINTER_BYTES]),
            Some(p) => {
                out.extend_from_slice(&p.id.0);
                let block = if view == View::Hash { 0 } else { p.block };
                out.extend_from_slice(&block.to_le_bytes());
                out.extend_from_slice(&p.len.to_le_bytes());
                out.push(p.kind as u8);
                out.extend_from_slice(&[0; 3]);
            }
        }
    }

    fn decode(r: &mut Reader<'_>) -> Result<Option<Pointer>> {
        let raw = r.bytes(POINTER_BYTES)?;
        if raw.iter().all(|&b| b == 0) {
            return Ok(None);
        }
        let mut id = [0; 32];
        id.copy_from_slice(&raw[..32]);
        let block = u64::from_le_bytes(raw[32..40].try_into().unwrap_or_default());
        let len = u32::from_le_bytes(raw[40..44].try_into().unwrap_or_default());
        let kind = Kind::from_u8(raw[44]).ok_or(Error::Corrupt("unknown object kind"))?;
        if raw[45..48] != [0; 3] {
            return Err(Error::Corrupt("pointer reserved bytes"));
        }
        if id == [0; 32] {
            return Err(Error::Corrupt("pointer with a zero ID"));
        }
        if len as usize > MAX_PAYLOAD {
            return Err(Error::Corrupt("object too large"));
        }
        if len == 0 && block != 0 {
            return Err(Error::Corrupt("empty object with a block"));
        }
        Ok(Some(Pointer {
            id: Id(id),
            block,
            len,
            kind,
        }))
    }

    fn decode_some(r: &mut Reader<'_>, kind: Kind, what: &'static str) -> Result<Pointer> {
        match Pointer::decode(r)? {
            Some(p) if p.kind == kind => Ok(p),
            _ => Err(Error::Corrupt(what)),
        }
    }

    fn decode_opt(r: &mut Reader<'_>, kind: Kind, what: &'static str) -> Result<Option<Pointer>> {
        match Pointer::decode(r)? {
            Some(p) if p.kind != kind => Err(Error::Corrupt(what)),
            p => Ok(p),
        }
    }
}

/// Whether an encoding is for the disk or for hashing (block numbers zeroed).
#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Disk,
    Hash,
}

/// Computes the ID of an object whose hash view is `view` (format §5).
fn hash_id(kind: Kind, view: &[u8]) -> Id {
    let mut h = blake3::Hasher::new();
    h.update(&[kind as u8]);
    h.update(&(view.len() as u32).to_le_bytes());
    h.update(view);
    Id(*h.finalize().as_bytes())
}

/// The ID of a blob holding `data`.
pub fn blob_id(data: &[u8]) -> Id {
    hash_id(Kind::Blob, data)
}

/// An object other than a blob: something with structure and embedded pointers.
pub trait Object: Sized {
    /// Its kind.
    const KIND: Kind;
    /// Appends the canonical encoding (or the hash view) to `out`.
    #[doc(hidden)]
    fn encode_view(&self, out: &mut Vec<u8>, hash_view: bool);
    /// Decodes a payload, refusing anything but the canonical encoding.
    fn decode(payload: &[u8]) -> Result<Self>;

    /// The payload as written to disk.
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_view(&mut out, false);
        out
    }

    /// The object's ID.
    fn id(&self) -> Id {
        let mut out = Vec::new();
        self.encode_view(&mut out, true);
        hash_id(Self::KIND, &out)
    }
}

fn view(hash_view: bool) -> View {
    if hash_view { View::Hash } else { View::Disk }
}

/// The payload must be exactly as long as the pointer says, and within the format's limit.
fn check_len(ptr: &Pointer, payload: &[u8]) -> Result<()> {
    if payload.len() != ptr.len as usize || payload.len() > MAX_PAYLOAD {
        return Err(Error::Corrupt("object length does not match its pointer"));
    }
    Ok(())
}

/// Verifies `payload` against `ptr` and decodes it.
pub fn decode_verified<T: Object>(ptr: &Pointer, payload: &[u8]) -> Result<T> {
    if ptr.kind != T::KIND {
        return Err(Error::Corrupt("pointer kind does not match the object"));
    }
    check_len(ptr, payload)?;
    let obj = T::decode(payload)?;
    if obj.id() != ptr.id {
        return Err(Error::Corrupt("object ID mismatch"));
    }
    Ok(obj)
}

/// Verifies a blob's bytes against its pointer.
pub fn verify_blob(ptr: &Pointer, data: &[u8]) -> Result<()> {
    check_len(ptr, data)?;
    if ptr.kind != Kind::Blob || blob_id(data) != ptr.id {
        return Err(Error::Corrupt("object ID mismatch"));
    }
    Ok(())
}

/// Whether `name` may appear in a directory (format §6.2).
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name != "."
        && name != ".."
        && !name.bytes().any(|b| b == b'/' || b == 0)
}

/// The kind of a directory entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    /// A file.
    File = 1,
    /// A directory.
    Dir = 2,
}

/// One entry of a [`Tree`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Its name.
    pub name: String,
    /// File or directory.
    pub kind: EntryKind,
    /// Last change, Unix seconds.
    pub mtime: i64,
    /// File size in bytes; 0 for a directory.
    pub size: u64,
    /// The file's blob or chunk list, or the directory's tree.
    pub pointer: Pointer,
}

impl Entry {
    /// Encoded size of this entry.
    pub fn encoded_len(name: &str) -> usize {
        ENTRY_FIXED + name.len()
    }
}

/// The pointer kind and length a file of `size` bytes must have.
pub fn file_pointer_shape(size: u64) -> (Kind, u64) {
    if size <= CHUNK_SIZE as u64 {
        (Kind::Blob, size)
    } else {
        let chunks = size.div_ceil(CHUNK_SIZE as u64);
        (Kind::ChunkList, 4 + chunks * POINTER_BYTES as u64)
    }
}

/// A directory: entries sorted by name (format §6.2).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Tree {
    /// Entries, sorted by name byte-wise, names unique.
    pub entries: Vec<Entry>,
}

impl Object for Tree {
    const KIND: Kind = Kind::Tree;

    fn encode_view(&self, out: &mut Vec<u8>, hash_view: bool) {
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            out.push(e.kind as u8);
            out.push(e.name.len() as u8);
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&e.mtime.to_le_bytes());
            out.extend_from_slice(&e.size.to_le_bytes());
            Pointer::encode(Some(&e.pointer), out, view(hash_view));
            out.extend_from_slice(e.name.as_bytes());
        }
    }

    fn decode(payload: &[u8]) -> Result<Tree> {
        let mut r = Reader::object(payload)?;
        let count = r.u32()? as usize;
        if count > payload.len() / ENTRY_FIXED {
            return Err(Error::Corrupt("tree entry count"));
        }
        let mut entries: Vec<Entry> = Vec::with_capacity(count);
        for _ in 0..count {
            let kind = match r.u8()? {
                1 => EntryKind::File,
                2 => EntryKind::Dir,
                _ => return Err(Error::Corrupt("tree entry kind")),
            };
            let name_len = r.u8()? as usize;
            if r.u16()? != 0 {
                return Err(Error::Corrupt("tree entry flags"));
            }
            let mtime = r.i64()?;
            let size = r.u64()?;
            let pointer = Pointer::decode(&mut r)?.ok_or(Error::Corrupt("null tree entry"))?;
            let name = r.string(name_len)?;
            if !valid_name(&name) {
                return Err(Error::Corrupt("tree entry name"));
            }
            let shape_ok = match kind {
                EntryKind::Dir => pointer.kind == Kind::Tree && size == 0,
                EntryKind::File => {
                    size <= MAX_FILE_SIZE
                        && file_pointer_shape(size) == (pointer.kind, u64::from(pointer.len))
                }
            };
            if !shape_ok {
                return Err(Error::Corrupt("tree entry pointer does not fit"));
            }
            if let Some(prev) = entries.last()
                && prev.name.as_bytes() >= name.as_bytes()
            {
                return Err(Error::Corrupt("tree entries not sorted"));
            }
            entries.push(Entry {
                name,
                kind,
                mtime,
                size,
                pointer,
            });
        }
        r.finish()?;
        Ok(Tree { entries })
    }
}

/// The blobs of a file larger than one chunk (format §6.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkList {
    /// The blobs in file order.
    pub chunks: Vec<Pointer>,
}

impl Object for ChunkList {
    const KIND: Kind = Kind::ChunkList;

    fn encode_view(&self, out: &mut Vec<u8>, hash_view: bool) {
        out.extend_from_slice(&(self.chunks.len() as u32).to_le_bytes());
        for c in &self.chunks {
            Pointer::encode(Some(c), out, view(hash_view));
        }
    }

    fn decode(payload: &[u8]) -> Result<ChunkList> {
        let mut r = Reader::object(payload)?;
        let count = r.u32()? as usize;
        if !(2..=MAX_CHUNKS).contains(&count) {
            return Err(Error::Corrupt("chunk count"));
        }
        let mut chunks = Vec::with_capacity(count);
        for i in 0..count {
            let c = Pointer::decode_some(&mut r, Kind::Blob, "chunk is not a blob")?;
            let full = c.len as usize == CHUNK_SIZE;
            if (i + 1 < count && !full) || c.len == 0 {
                return Err(Error::Corrupt("chunk length"));
            }
            chunks.push(c);
        }
        r.finish()?;
        Ok(ChunkList { chunks })
    }
}

/// One version of the volume, with provenance (format §6.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    /// The root tree.
    pub root: Pointer,
    /// The previous commit; `None` for the first.
    pub parent: Option<Pointer>,
    /// When it was committed, Unix seconds.
    pub time: i64,
    /// The writer's uid (0 = the system).
    pub principal: u64,
    /// BLAKE3 of the writing program's binary; zero when unknown.
    pub program: [u8; 32],
    /// The Budget charged (0 = none).
    pub budget: u64,
    /// Bytes this commit newly allocated.
    pub new_bytes: u64,
    /// Free text, at most [`MAX_MESSAGE`] bytes.
    pub message: String,
}

impl Object for Commit {
    const KIND: Kind = Kind::Commit;

    fn encode_view(&self, out: &mut Vec<u8>, hash_view: bool) {
        Pointer::encode(Some(&self.root), out, view(hash_view));
        Pointer::encode(self.parent.as_ref(), out, view(hash_view));
        out.extend_from_slice(&self.time.to_le_bytes());
        out.extend_from_slice(&self.principal.to_le_bytes());
        out.extend_from_slice(&self.program);
        out.extend_from_slice(&self.budget.to_le_bytes());
        out.extend_from_slice(&self.new_bytes.to_le_bytes());
        out.extend_from_slice(&(self.message.len() as u16).to_le_bytes());
        out.extend_from_slice(self.message.as_bytes());
    }

    fn decode(payload: &[u8]) -> Result<Commit> {
        let mut r = Reader::object(payload)?;
        let root = Pointer::decode_some(&mut r, Kind::Tree, "commit root is not a tree")?;
        let parent = Pointer::decode_opt(&mut r, Kind::Commit, "commit parent")?;
        let time = r.i64()?;
        let principal = r.u64()?;
        let mut program = [0; 32];
        program.copy_from_slice(r.bytes(32)?);
        let budget = r.u64()?;
        let new_bytes = r.u64()?;
        let len = r.u16()? as usize;
        if len > MAX_MESSAGE {
            return Err(Error::Corrupt("commit message too long"));
        }
        let message = r.string(len)?;
        r.finish()?;
        Ok(Commit {
            root,
            parent,
            time,
            principal,
            program,
            budget,
            new_bytes,
            message,
        })
    }
}

/// A named commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// Its name, 1–64 bytes.
    pub name: String,
    /// The commit.
    pub commit: Pointer,
    /// When the snapshot was taken.
    pub time: i64,
}

/// A replacement parent for a commit, written by GC (format §6.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Graft {
    /// The commit whose parent is replaced.
    pub commit: Id,
    /// Its effective parent; `None` ends history there.
    pub parent: Option<Pointer>,
}

/// Snapshots, retention policy and grafts (format §6.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refs {
    /// Keep every commit younger than this.
    pub keep_all_secs: u64,
    /// Then keep one commit per UTC day this long; 0 = forever.
    pub keep_daily_secs: u64,
    /// Sorted by name, unique.
    pub snapshots: Vec<Snapshot>,
    /// Sorted by commit ID, unique.
    pub grafts: Vec<Graft>,
}

impl Default for Refs {
    fn default() -> Self {
        Refs {
            keep_all_secs: DEFAULT_KEEP_ALL_SECS,
            keep_daily_secs: DEFAULT_KEEP_DAILY_SECS,
            snapshots: Vec::new(),
            grafts: Vec::new(),
        }
    }
}

impl Refs {
    /// The effective parent of `commit` (format §6.4): the graft when there is one.
    pub fn effective_parent(&self, commit_id: &Id, commit: &Commit) -> Option<Pointer> {
        match self.grafts.binary_search_by(|g| g.commit.cmp(commit_id)) {
            Ok(i) => self.grafts[i].parent,
            Err(_) => commit.parent,
        }
    }
}

impl Object for Refs {
    const KIND: Kind = Kind::Refs;

    fn encode_view(&self, out: &mut Vec<u8>, hash_view: bool) {
        out.extend_from_slice(&self.keep_all_secs.to_le_bytes());
        out.extend_from_slice(&self.keep_daily_secs.to_le_bytes());
        out.extend_from_slice(&(self.snapshots.len() as u16).to_le_bytes());
        for s in &self.snapshots {
            out.push(s.name.len() as u8);
            out.extend_from_slice(s.name.as_bytes());
            Pointer::encode(Some(&s.commit), out, view(hash_view));
            out.extend_from_slice(&s.time.to_le_bytes());
        }
        out.extend_from_slice(&(self.grafts.len() as u32).to_le_bytes());
        for g in &self.grafts {
            out.extend_from_slice(&g.commit.0);
            Pointer::encode(g.parent.as_ref(), out, view(hash_view));
        }
    }

    fn decode(payload: &[u8]) -> Result<Refs> {
        let mut r = Reader::object(payload)?;
        let keep_all_secs = r.u64()?;
        let keep_daily_secs = r.u64()?;
        let count = r.u16()? as usize;
        let mut snapshots: Vec<Snapshot> = Vec::new();
        for _ in 0..count {
            let len = r.u8()? as usize;
            if !(1..=MAX_SNAPSHOT_NAME).contains(&len) {
                return Err(Error::Corrupt("snapshot name length"));
            }
            let name = r.string(len)?;
            let commit = Pointer::decode_some(&mut r, Kind::Commit, "snapshot is not a commit")?;
            let time = r.i64()?;
            if let Some(prev) = snapshots.last()
                && prev.name.as_bytes() >= name.as_bytes()
            {
                return Err(Error::Corrupt("snapshots not sorted"));
            }
            snapshots.push(Snapshot { name, commit, time });
        }
        let count = r.u32()? as usize;
        if count > payload.len() / (32 + POINTER_BYTES) {
            return Err(Error::Corrupt("graft count"));
        }
        let mut grafts: Vec<Graft> = Vec::with_capacity(count);
        for _ in 0..count {
            let mut id = [0; 32];
            id.copy_from_slice(r.bytes(32)?);
            let parent = Pointer::decode_opt(&mut r, Kind::Commit, "graft parent")?;
            if let Some(prev) = grafts.last()
                && prev.commit.0 >= id
            {
                return Err(Error::Corrupt("grafts not sorted"));
            }
            grafts.push(Graft {
                commit: Id(id),
                parent,
            });
        }
        r.finish()?;
        Ok(Refs {
            keep_all_secs,
            keep_daily_secs,
            snapshots,
            grafts,
        })
    }
}

/// The superblock (format §7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Superblock {
    /// Volume size in blocks.
    pub total_blocks: u64,
    /// Incremented by every superblock write.
    pub sequence: u64,
    /// Chosen by mkfs.
    pub volume_id: [u8; 16],
    /// The newest commit.
    pub head: Pointer,
    /// The refs object.
    pub refs: Pointer,
    /// When this superblock was written.
    pub time: i64,
}

impl Superblock {
    /// The block this superblock is written to: A for even sequences, B for odd.
    pub fn slot(&self) -> u64 {
        if self.sequence.is_multiple_of(2) {
            SUPERBLOCK_A
        } else {
            SUPERBLOCK_B
        }
    }

    /// The whole block.
    pub fn encode(&self) -> [u8; BLOCK_SIZE] {
        let mut out = Vec::with_capacity(BLOCK_SIZE);
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&(BLOCK_SIZE as u32).to_le_bytes());
        out.extend_from_slice(&self.total_blocks.to_le_bytes());
        out.extend_from_slice(&self.sequence.to_le_bytes());
        out.extend_from_slice(&self.volume_id);
        Pointer::encode(Some(&self.head), &mut out, View::Disk);
        Pointer::encode(Some(&self.refs), &mut out, View::Disk);
        out.extend_from_slice(&self.time.to_le_bytes());
        out.resize(SUPERBLOCK_CHECKED, 0);
        let sum = blake3::hash(&out);
        out.extend_from_slice(sum.as_bytes());
        let mut block = [0; BLOCK_SIZE];
        block.copy_from_slice(&out);
        block
    }

    /// Decodes and checks a superblock block; `None` when the slot is not valid (format §8).
    pub fn decode(block: &[u8; BLOCK_SIZE]) -> Option<Superblock> {
        let sum = blake3::hash(&block[..SUPERBLOCK_CHECKED]);
        if sum.as_bytes()[..] != block[SUPERBLOCK_CHECKED..] {
            return None;
        }
        let mut r = Reader::new(&block[..SUPERBLOCK_CHECKED]);
        if r.bytes(8).ok()? != MAGIC
            || r.u32().ok()? != VERSION
            || r.u32().ok()? != BLOCK_SIZE as u32
        {
            return None;
        }
        let total_blocks = r.u64().ok()?;
        let sequence = r.u64().ok()?;
        let mut volume_id = [0; 16];
        volume_id.copy_from_slice(r.bytes(16).ok()?);
        let head = Pointer::decode_some(&mut r, Kind::Commit, "").ok()?;
        let refs = Pointer::decode_some(&mut r, Kind::Refs, "").ok()?;
        let time = r.i64().ok()?;
        if r.rest().iter().any(|&b| b != 0) || sequence == 0 || total_blocks < MIN_BLOCKS {
            return None;
        }
        Some(Superblock {
            total_blocks,
            sequence,
            volume_id,
            head,
            refs,
            time,
        })
    }
}

/// A bounds-checked little-endian reader; running out is [`Error::Corrupt`].
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }

    /// A reader over an object payload, which is never larger than [`MAX_PAYLOAD`].
    fn object(payload: &'a [u8]) -> Result<Self> {
        if payload.len() > MAX_PAYLOAD {
            return Err(Error::Corrupt("object too large"));
        }
        Ok(Reader::new(payload))
    }

    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&e| e <= self.buf.len())
            .ok_or(Error::Corrupt("object truncated"))?;
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut a = [0; N];
        a.copy_from_slice(self.bytes(N)?);
        Ok(a)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.array()?))
    }

    fn string(&mut self, n: usize) -> Result<String> {
        let b = self.bytes(n)?;
        core::str::from_utf8(b)
            .map(String::from)
            .map_err(|_| Error::Corrupt("invalid UTF-8"))
    }

    fn rest(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }

    fn finish(&self) -> Result<()> {
        if self.pos == self.buf.len() {
            Ok(())
        } else {
            Err(Error::Corrupt("trailing bytes after object"))
        }
    }
}
