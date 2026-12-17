//! The store: open and mkfs, the in-memory free map and dedup index, object reads and writes,
//! and commits through the A/B superblocks (format §8–§11).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use crate::device::{Block, BlockDevice};
use crate::error::{Error, Result};
use crate::format::{
    BLOCK_SIZE, CHUNK_SIZE, ChunkList, Commit, Entry, EntryKind, Id, Kind, MAX_FILE_SIZE,
    MAX_MESSAGE, MAX_PAYLOAD, MIN_BLOCKS, Object, Pointer, Refs, SUPERBLOCK_A, SUPERBLOCK_B,
    Superblock, Tree, blob_id, decode_verified, verify_blob,
};
use crate::path::{self, Dir};

/// Who made a commit and why (format §6.3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitMeta {
    /// The writer's uid, from its IPC badge (0 = the system).
    pub principal: u64,
    /// BLAKE3 of the writing program's binary as `svcmgr` recorded it; zero when unknown.
    pub program: [u8; 32],
    /// The Budget charged for the write (0 = none).
    pub budget: u64,
    /// Free text, at most [`MAX_MESSAGE`] bytes.
    pub message: String,
}

/// Options for [`Store::mkfs`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MkfsOptions {
    /// The volume's ID, never changed afterwards.
    pub volume_id: [u8; 16],
    /// The time of the first commit, Unix seconds.
    pub time: i64,
}

/// What a path names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Metadata {
    /// File or directory.
    pub kind: EntryKind,
    /// File size in bytes; 0 for a directory.
    pub size: u64,
    /// Last change, Unix seconds.
    pub mtime: i64,
}

/// One entry of a directory listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    /// Its name.
    pub name: String,
    /// Its metadata.
    pub meta: Metadata,
}

/// Free blocks ordinary writes leave alone, so that GC (and deleting a snapshot) can always
/// write the new `Refs` object that frees space, even on a volume that writes filled up. It is
/// kept as one contiguous run, as long as the largest object, so any `Refs` fits in it however
/// fragmented the rest of the volume is. If GC frees space only in shorter holes, the longest
/// free run is kept instead; a `Refs` update that does not grow it then always fits, because
/// the `Refs` it replaced leaves a run of its own size. Ordinary writes also leave this many
/// blocks free in all.
pub(crate) const GC_RESERVE: u64 = 16;

/// A dedup index entry.
#[derive(Clone, Copy)]
pub(crate) struct Indexed {
    pub(crate) ptr: Pointer,
    /// Whether this copy's bytes were verified (or written) by this store. The open walk never
    /// reads blobs, so a blob is verified on its first dedup hit.
    pub(crate) verified: bool,
    /// BLAKE3 of the payload as stored, block numbers included. IDs leave block numbers out, so
    /// a list or tree with the same ID may still point at other copies of its children (a blob
    /// rewritten because the old copy was damaged); only an identical encoding is shared.
    pub(crate) stored: [u8; 32],
}

/// An open volume.
pub struct Store<D: BlockDevice> {
    pub(crate) dev: D,
    pub(crate) sb: Superblock,
    pub(crate) refs: Refs,
    pub(crate) head_commit: Commit,
    /// One bit per block: set when a reachable (or pending) object or a superblock uses it.
    used: Vec<u64>,
    /// Bits set in `used`.
    used_count: u64,
    /// Whether allocations may take the [`GC_RESERVE`] (only the refs updates that free space).
    pub(crate) use_reserve: bool,
    /// The reserve's contiguous run (start, length), once one has been picked.
    reserve_at: Option<(u64, u64)>,
    pub(crate) cursor: u64,
    /// ID → (pointer, whether its bytes were verified or written by this store). The open walk
    /// never reads blobs, so a blob is verified on its first dedup hit.
    pub(crate) index: BTreeMap<Id, Indexed>,
    /// Released blocks whose writes may still be in flight: kept in use until the next
    /// successful flush, so that a late write can never land on a block reused since.
    quarantine: Vec<Pointer>,
    degraded: bool,
    pub(crate) poisoned: bool,
}

impl<D: BlockDevice> Store<D> {
    /// Formats `dev` as an empty volume (format §11) and opens it.
    pub fn mkfs(dev: D, opts: MkfsOptions) -> Result<Store<D>> {
        let total = dev.block_count();
        if total < MIN_BLOCKS {
            return Err(Error::DeviceTooSmall);
        }
        // Writes a previous owner left in flight must not land on the new objects.
        let mut dev = dev;
        dev.flush()?;
        let placeholder = Pointer {
            id: Id([0; 32]),
            block: 0,
            len: 0,
            kind: Kind::Commit,
        };
        let mut store = Store {
            dev,
            sb: Superblock {
                total_blocks: total,
                sequence: 0,
                volume_id: opts.volume_id,
                head: placeholder,
                refs: placeholder,
                time: opts.time,
            },
            refs: Refs::default(),
            head_commit: Commit {
                root: placeholder,
                parent: None,
                time: opts.time,
                principal: 0,
                program: [0; 32],
                budget: 0,
                new_bytes: 0,
                message: String::new(),
            },
            used: Vec::new(),
            used_count: 0,
            use_reserve: false,
            reserve_at: None,
            cursor: 1,
            index: BTreeMap::new(),
            quarantine: Vec::new(),
            degraded: false,
            poisoned: false,
        };
        store.reset_space();
        let mut pending = Vec::new();
        let root = store.write_object(&Tree::default(), &mut pending)?;
        let refs = Refs::default();
        store.sb.refs = store.write_object(&refs, &mut pending)?;
        store.refs = refs;
        let meta = CommitMeta {
            message: String::from("mkfs"),
            ..CommitMeta::default()
        };
        store.finish_commit(root, None, &mut pending, &meta, opts.time)?;
        Ok(store)
    }

    /// Opens a volume (format §8): the newest valid superblock whose head verifies, falling back
    /// to the other slot (and reporting [`degraded`](Self::degraded)) when it does not.
    pub fn open(mut dev: D) -> Result<Store<D>> {
        // Whoever used the device before may have left writes in flight; once they are durable,
        // every unreachable block is safe to reuse.
        dev.flush()?;
        let mut slots = Vec::new();
        for block in [SUPERBLOCK_A, SUPERBLOCK_B] {
            let mut buf: Block = [0; BLOCK_SIZE];
            dev.read(block, &mut buf)?;
            // A superblock outside its own slot would let the next write replace the only
            // valid copy, so it does not count.
            if let Some(sb) = Superblock::decode(&buf)
                && sb.total_blocks <= dev.block_count()
                && sb.slot() == block
            {
                slots.push(sb);
            }
        }
        // Each slot only holds one parity of sequence, so the two never tie.
        slots.sort_by_key(|s| core::cmp::Reverse(s.sequence));
        let mut last = Error::NotAVolume;
        let mut store = None;
        let mut rejected = None;
        for (i, sb) in slots.into_iter().enumerate() {
            let slot = sb.slot();
            let mut s = Store {
                dev,
                head_commit: Commit {
                    root: sb.head,
                    parent: None,
                    time: 0,
                    principal: 0,
                    program: [0; 32],
                    budget: 0,
                    new_bytes: 0,
                    message: String::new(),
                },
                sb,
                refs: Refs::default(),
                used: Vec::new(),
                used_count: 0,
                use_reserve: false,
                reserve_at: None,
                cursor: 1,
                index: BTreeMap::new(),
                quarantine: Vec::new(),
                degraded: i > 0,
                poisoned: false,
            };
            s.reset_space();
            match s.load_head().and_then(|()| s.walk()) {
                Ok(()) => {
                    store = Some(s);
                    break;
                }
                Err(Error::Corrupt(why)) => {
                    last = Error::Corrupt(why);
                    rejected = Some(slot);
                    dev = s.dev;
                }
                Err(e) => return Err(e),
            }
        }
        let mut store = store.ok_or(last)?;
        if let Some(slot) = rejected {
            // The rejected superblock still has a valid checksum, but its objects now count as
            // free. Once one of them is reused, a later open could pick that superblock again
            // and find other data in its blocks, so erase it before anything is written.
            store.dev.write(slot, &[0; BLOCK_SIZE])?;
            store.dev.flush()?;
        }
        Ok(store)
    }

    /// Reads and verifies the head commit, its root tree and the refs object.
    fn load_head(&mut self) -> Result<()> {
        let head = self.sb.head;
        let refs = self.sb.refs;
        self.head_commit = self.read_object(&head)?;
        let root = self.head_commit.root;
        self.read_object::<Tree>(&root)?;
        self.refs = self.read_object(&refs)?;
        Ok(())
    }

    /// Rebuilds the free map and the dedup index from the reachable set (format §9).
    pub(crate) fn walk(&mut self) -> Result<()> {
        self.reset_space();
        // Each pointer with the file size a tree entry gives it, for chunk lists.
        let mut stack: Vec<(Pointer, Option<u64>)> =
            Vec::from([(self.sb.refs, None), (self.sb.head, None)]);
        stack.extend(self.refs.snapshots.iter().map(|s| (s.commit, None)));
        let mut seen = BTreeSet::new();
        let mut list_sizes: BTreeMap<Pointer, u64> = BTreeMap::new();
        while let Some((ptr, size)) = stack.pop() {
            if !seen.insert(ptr) {
                if let (Some(want), Some(have)) = (size, list_sizes.get(&ptr))
                    && want != *have
                {
                    return Err(Error::Corrupt("file size does not match its chunks"));
                }
                continue;
            }
            self.check_range(&ptr)?;
            if (0..ptr.blocks()).any(|i| self.is_used(ptr.block + i)) {
                return Err(Error::Corrupt("objects overlap"));
            }
            self.mark(&ptr, true);
            let mut stored = ptr.id.0;
            match ptr.kind {
                Kind::Commit => {
                    let (c, h) = self.read_stored::<Commit>(&ptr)?;
                    stored = h;
                    stack.push((c.root, None));
                    stack.extend(self.refs.effective_parent(&ptr.id, &c).map(|p| (p, None)));
                }
                Kind::Tree => {
                    let (t, h) = self.read_stored::<Tree>(&ptr)?;
                    stored = h;
                    stack.extend(t.entries.iter().map(|e| (e.pointer, Some(e.size))));
                }
                Kind::ChunkList => {
                    let (l, h) = self.read_stored::<ChunkList>(&ptr)?;
                    stored = h;
                    let total: u64 = l.chunks.iter().map(|c| u64::from(c.len)).sum();
                    if size.is_some_and(|want| want != total) {
                        return Err(Error::Corrupt("file size does not match its chunks"));
                    }
                    list_sizes.insert(ptr, total);
                    stack.extend(l.chunks.iter().map(|c| (*c, None)));
                }
                Kind::Refs => stored = self.read_stored::<Refs>(&ptr)?.1,
                Kind::Blob => {}
            }
            // Everything but blobs was just read and verified.
            self.index.entry(ptr.id).or_insert(Indexed {
                ptr,
                verified: ptr.kind != Kind::Blob,
                stored,
            });
        }
        self.cursor = 1;
        Ok(())
    }

    /// Starts a transaction whose changes all carry `time` (Unix seconds).
    pub fn begin(&mut self, time: i64) -> Result<Transaction<'_, D>> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        let root_ptr = self.head_commit.root;
        let root = Dir::load(self, &root_ptr, self.head_commit.time)?;
        Ok(Transaction {
            store: self,
            root,
            time,
            pending: Vec::new(),
        })
    }

    /// The head commit's pointer.
    pub fn head(&self) -> Pointer {
        self.sb.head
    }

    /// The head commit.
    pub fn head_commit(&self) -> &Commit {
        &self.head_commit
    }

    /// The refs object (snapshots, retention policy, grafts).
    pub fn refs(&self) -> &Refs {
        &self.refs
    }

    /// The current superblock.
    pub fn superblock(&self) -> &Superblock {
        &self.sb
    }

    /// Whether open fell back to the older superblock because the newer one's head failed
    /// verification.
    pub fn degraded(&self) -> bool {
        self.degraded
    }

    /// Whether a superblock write failed, leaving the on-disk state unknown: every change and
    /// most reads fail with [`Error::Poisoned`] until the volume is opened again.
    pub fn poisoned(&self) -> bool {
        self.poisoned
    }

    /// Blocks in use, superblocks included.
    pub fn used_blocks(&self) -> u64 {
        self.used_count
    }

    /// Blocks free for new objects.
    pub fn free_blocks(&self) -> u64 {
        self.sb.total_blocks - self.used_blocks()
    }

    /// Flushes the device and frees blocks that were only waiting for one.
    pub fn flush(&mut self) -> Result<()> {
        self.dev.flush()?;
        self.drain_quarantine();
        Ok(())
    }

    /// Gives the device back after trying to flush it. If that flush fails, writes of this store
    /// may still be in flight, and the next owner must flush successfully before reusing any
    /// block ([`Store::open`] and [`Store::mkfs`] do). Call [`flush`](Self::flush) first to
    /// find out.
    pub fn into_device(mut self) -> D {
        let _ = self.dev.flush();
        self.dev
    }

    /// Metadata of `path` in the head commit.
    pub fn stat(&mut self, path: &str) -> Result<Metadata> {
        let comps = path::parse(path)?;
        match self.lookup_at_head(&comps)? {
            None => Ok(Metadata {
                kind: EntryKind::Dir,
                size: 0,
                mtime: self.head_commit.time,
            }),
            Some(e) => Ok(meta(&e)),
        }
    }

    /// The tree entry for `path` in the head commit (with its object pointer); `None` for the
    /// root, which has no entry.
    pub fn entry(&mut self, path: &str) -> Result<Option<Entry>> {
        let comps = path::parse(path)?;
        self.lookup_at_head(&comps)
    }

    /// Contents of the file at `path` in the head commit.
    pub fn read_file(&mut self, path: &str) -> Result<Vec<u8>> {
        let comps = path::parse(path)?;
        match self.lookup_at_head(&comps)? {
            None => Err(Error::IsADirectory),
            Some(e) => self.read_file_entry(&e),
        }
    }

    /// Up to `len` bytes of the file at `path` in the head commit, from `offset`, and the file's
    /// size. Only the chunks the range covers are read, so a large file never has to fit in
    /// memory; a range past the end reads nothing.
    pub fn read_range(&mut self, path: &str, offset: u64, len: usize) -> Result<(Vec<u8>, u64)> {
        let comps = path::parse(path)?;
        match self.lookup_at_head(&comps)? {
            None => Err(Error::IsADirectory),
            Some(e) => self.read_entry_range(&e, offset, len),
        }
    }

    pub(crate) fn read_entry_range(
        &mut self,
        e: &Entry,
        offset: u64,
        len: usize,
    ) -> Result<(Vec<u8>, u64)> {
        if e.kind != EntryKind::File {
            return Err(Error::IsADirectory);
        }
        let start = offset.min(e.size);
        let end = start.saturating_add(len as u64).min(e.size);
        let mismatch = Error::Corrupt("file size does not match its data");
        if e.pointer.kind == Kind::Blob {
            let data = self.read_blob(&e.pointer)?;
            if data.len() as u64 != e.size {
                return Err(mismatch);
            }
            return Ok((data[start as usize..end as usize].to_vec(), e.size));
        }
        let list: ChunkList = self.read_object(&e.pointer)?;
        if list.chunks.iter().map(|c| u64::from(c.len)).sum::<u64>() != e.size {
            return Err(mismatch);
        }
        let mut out = Vec::with_capacity((end - start) as usize);
        let mut at = 0u64;
        for c in &list.chunks {
            let (from, to) = (at, at + u64::from(c.len));
            at = to;
            if to <= start {
                continue;
            }
            if from >= end {
                break;
            }
            let data = self.read_blob(c)?;
            out.extend_from_slice(
                &data[(start.max(from) - from) as usize..(end.min(to) - from) as usize],
            );
        }
        Ok((out, e.size))
    }

    /// Entries of the directory at `path` in the head commit, sorted by name.
    pub fn list(&mut self, path: &str) -> Result<Vec<DirEntry>> {
        let comps = path::parse(path)?;
        let tree = match self.lookup_at_head(&comps)? {
            None => self.head_commit.root,
            Some(e) if e.kind == EntryKind::Dir => e.pointer,
            Some(_) => return Err(Error::NotADirectory),
        };
        self.list_tree(&tree)
    }

    /// The entry `comps` names below the head's root; `None` for the root itself.
    fn lookup_at_head(&mut self, comps: &[&str]) -> Result<Option<Entry>> {
        if comps.is_empty() {
            return Ok(None);
        }
        let root = self.head_commit.root;
        self.lookup_in_tree(&root, comps).map(Some)
    }

    /// Follows `comps` (non-empty) down from the tree at `tree`.
    pub(crate) fn lookup_in_tree(&mut self, tree: &Pointer, comps: &[&str]) -> Result<Entry> {
        let mut ptr = *tree;
        for (i, name) in comps.iter().enumerate() {
            let t: Tree = self.read_object(&ptr)?;
            let e = t
                .entries
                .into_iter()
                .find(|e| e.name == *name)
                .ok_or(Error::NotFound)?;
            if i + 1 == comps.len() {
                return Ok(e);
            }
            if e.kind != EntryKind::Dir {
                return Err(Error::NotADirectory);
            }
            ptr = e.pointer;
        }
        Err(Error::NotFound)
    }

    pub(crate) fn list_tree(&mut self, tree: &Pointer) -> Result<Vec<DirEntry>> {
        let t: Tree = self.read_object(tree)?;
        Ok(t.entries
            .into_iter()
            .map(|e| DirEntry {
                meta: meta(&e),
                name: e.name,
            })
            .collect())
    }

    /// Reads a file's bytes through its blob or chunk list.
    pub(crate) fn read_file_entry(&mut self, e: &Entry) -> Result<Vec<u8>> {
        if e.kind != EntryKind::File {
            return Err(Error::IsADirectory);
        }
        let data = match e.pointer.kind {
            Kind::Blob => self.read_blob(&e.pointer)?,
            _ => {
                let list: ChunkList = self.read_object(&e.pointer)?;
                let mut data = Vec::with_capacity(e.size as usize);
                for c in &list.chunks {
                    data.extend_from_slice(&self.read_blob(c)?);
                }
                data
            }
        };
        if data.len() as u64 != e.size {
            return Err(Error::Corrupt("file size does not match its data"));
        }
        Ok(data)
    }

    /// Writes a file's data as one blob or as blobs plus a chunk list.
    pub(crate) fn write_file_data(
        &mut self,
        data: &[u8],
        pending: &mut Vec<Pointer>,
    ) -> Result<Pointer> {
        if data.len() as u64 > MAX_FILE_SIZE {
            return Err(Error::FileTooLarge);
        }
        if data.len() <= CHUNK_SIZE {
            return self.write_blob(data, pending);
        }
        let mut chunks = Vec::new();
        for c in data.chunks(CHUNK_SIZE) {
            chunks.push(self.write_blob(c, pending)?);
        }
        self.write_object(&ChunkList { chunks }, pending)
    }

    // ---- objects ----

    fn check_range(&self, ptr: &Pointer) -> Result<()> {
        let n = ptr.blocks();
        if n == 0 {
            return Ok(());
        }
        let end = ptr
            .block
            .checked_add(n)
            .ok_or(Error::Corrupt("pointer range"))?;
        let hits = |sb: u64| ptr.block <= sb && sb < end;
        if end > self.sb.total_blocks || hits(SUPERBLOCK_A) || hits(SUPERBLOCK_B) {
            return Err(Error::Corrupt("pointer outside the data area"));
        }
        Ok(())
    }

    fn read_payload(&mut self, ptr: &Pointer) -> Result<Vec<u8>> {
        self.check_range(ptr)?;
        let mut out = Vec::with_capacity(ptr.blocks() as usize * BLOCK_SIZE);
        let mut buf: Block = [0; BLOCK_SIZE];
        for i in 0..ptr.blocks() {
            self.dev.read(ptr.block + i, &mut buf)?;
            out.extend_from_slice(&buf);
        }
        out.truncate(ptr.len as usize);
        Ok(out)
    }

    /// [`read_object`](Self::read_object), plus BLAKE3 of the payload as stored.
    fn read_stored<T: Object>(&mut self, ptr: &Pointer) -> Result<(T, [u8; 32])> {
        let payload = self.read_payload(ptr)?;
        let obj = decode_verified(ptr, &payload)?;
        Ok((obj, *blake3::hash(&payload).as_bytes()))
    }

    /// Reads, verifies and decodes a structured object.
    pub(crate) fn read_object<T: Object>(&mut self, ptr: &Pointer) -> Result<T> {
        let payload = self.read_payload(ptr)?;
        decode_verified(ptr, &payload)
    }

    /// Reads and verifies a blob.
    pub(crate) fn read_blob(&mut self, ptr: &Pointer) -> Result<Vec<u8>> {
        let data = self.read_payload(ptr)?;
        verify_blob(ptr, &data)?;
        Ok(data)
    }

    pub(crate) fn write_object<T: Object>(
        &mut self,
        obj: &T,
        pending: &mut Vec<Pointer>,
    ) -> Result<Pointer> {
        let payload = obj.encode();
        self.write_payload(T::KIND, obj.id(), &payload, pending)
    }

    pub(crate) fn write_blob(
        &mut self,
        data: &[u8],
        pending: &mut Vec<Pointer>,
    ) -> Result<Pointer> {
        self.write_payload(Kind::Blob, blob_id(data), data, pending)
    }

    /// Writes a payload into free blocks unless the dedup index already has it (format §10).
    fn write_payload(
        &mut self,
        kind: Kind,
        id: Id,
        payload: &[u8],
        pending: &mut Vec<Pointer>,
    ) -> Result<Pointer> {
        if payload.len() > MAX_PAYLOAD {
            return Err(Error::DirectoryFull);
        }
        let stored = if kind == Kind::Blob {
            id.0
        } else {
            *blake3::hash(payload).as_bytes()
        };
        if let Some(&hit) = self.index.get(&id) {
            if hit.verified && hit.stored == stored {
                return Ok(hit.ptr);
            }
            if kind == Kind::Blob {
                // A blob the open walk did not read: make sure the copy is good before sharing
                // it. A damaged copy stays where it is (old commits point to it); new
                // references get a fresh one.
                match self.read_blob(&hit.ptr) {
                    Ok(_) => {
                        self.index.insert(
                            id,
                            Indexed {
                                verified: true,
                                ..hit
                            },
                        );
                        return Ok(hit.ptr);
                    }
                    Err(Error::Corrupt(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        let len = payload.len() as u32;
        let blocks = u64::from(len).div_ceil(BLOCK_SIZE as u64);
        let block = if blocks == 0 {
            0
        } else {
            match self.allocate(blocks) {
                Some(b) => b,
                // Blocks given up earlier may only be waiting for a flush.
                None if !self.quarantine.is_empty() => {
                    self.dev.flush()?;
                    self.drain_quarantine();
                    self.allocate(blocks).ok_or(Error::NoSpace)?
                }
                None => return Err(Error::NoSpace),
            }
        };
        let ptr = Pointer {
            id,
            block,
            len,
            kind,
        };
        // Reserve the range before writing: if a write fails, the pending entry still sends the
        // range through the quarantine.
        self.mark(&ptr, true);
        pending.push(ptr);
        let mut buf: Block = [0; BLOCK_SIZE];
        for (i, chunk) in payload.chunks(BLOCK_SIZE).enumerate() {
            buf[..chunk.len()].copy_from_slice(chunk);
            buf[chunk.len()..].fill(0);
            self.dev.write(block + i as u64, &buf)?;
        }
        self.index.insert(
            id,
            Indexed {
                ptr,
                verified: true,
                stored,
            },
        );
        Ok(ptr)
    }

    /// Forgets objects written by a transaction that no longer needs them. Their blocks become
    /// free once a flush has made their writes durable: now, if the flush succeeds, or at the
    /// next successful flush.
    pub(crate) fn release(&mut self, ptrs: &[Pointer]) {
        self.forget(ptrs);
        if !self.quarantine.is_empty() && self.dev.flush().is_ok() {
            self.drain_quarantine();
        }
    }

    /// Drops objects from the dedup index and quarantines their blocks.
    pub(crate) fn forget(&mut self, ptrs: &[Pointer]) {
        for p in ptrs {
            if self.index.get(&p.id).map(|e| e.ptr) == Some(*p) {
                self.index.remove(&p.id);
            }
            if p.blocks() > 0 {
                self.quarantine.push(*p);
            }
        }
    }

    /// Frees quarantined blocks; call only after a successful flush.
    pub(crate) fn drain_quarantine(&mut self) {
        for p in core::mem::take(&mut self.quarantine) {
            self.mark(&p, false);
        }
    }

    /// Writes the commit and the next superblock (format §8). On success the new head is live
    /// and every pending object reachable from it is committed; unreachable ones are released.
    pub(crate) fn finish_commit(
        &mut self,
        root: Pointer,
        parent: Option<Pointer>,
        pending: &mut Vec<Pointer>,
        meta: &CommitMeta,
        time: i64,
    ) -> Result<Pointer> {
        self.finish_commit_within(root, parent, pending, meta, time, u64::MAX)
    }

    /// [`Store::finish_commit`], refused with [`Error::OverLimit`] before anything is published
    /// if the commit's `new_bytes` would exceed `max_new_bytes`.
    pub(crate) fn finish_commit_within(
        &mut self,
        root: Pointer,
        parent: Option<Pointer>,
        pending: &mut Vec<Pointer>,
        meta: &CommitMeta,
        time: i64,
        max_new_bytes: u64,
    ) -> Result<Pointer> {
        if meta.message.len() > MAX_MESSAGE {
            self.release(pending);
            return Err(Error::TooLong);
        }
        let result = self.try_commit(root, parent, pending, meta, time, max_new_bytes);
        if result.is_err() {
            self.release(pending);
        }
        pending.clear();
        result
    }

    fn try_commit(
        &mut self,
        root: Pointer,
        parent: Option<Pointer>,
        pending: &mut Vec<Pointer>,
        meta: &CommitMeta,
        time: i64,
        max_new_bytes: u64,
    ) -> Result<Pointer> {
        // Release what this transaction wrote but no longer uses (a file overwritten twice).
        let keep = self.pending_reachable(&root, pending)?;
        let (kept, orphans): (Vec<Pointer>, Vec<Pointer>) =
            pending.iter().partition(|p| keep.contains(*p));
        self.forget(&orphans);
        *pending = kept;
        let mut commit = Commit {
            root,
            parent,
            time,
            principal: meta.principal,
            program: meta.program,
            budget: meta.budget,
            new_bytes: 0,
            message: meta.message.clone(),
        };
        let own_blocks = (commit.encode().len() as u64).div_ceil(BLOCK_SIZE as u64);
        let written: u64 = pending.iter().map(Pointer::blocks).sum();
        commit.new_bytes = (written + own_blocks) * BLOCK_SIZE as u64;
        if commit.new_bytes > max_new_bytes {
            return Err(Error::OverLimit);
        }
        self.next_sequence()?;
        let head = self.write_object(&commit, pending)?;
        let refs = self.sb.refs;
        self.publish(head, refs, time)?;
        self.head_commit = commit;
        Ok(head)
    }

    fn next_sequence(&self) -> Result<u64> {
        self.sb
            .sequence
            .checked_add(1)
            .ok_or(Error::Corrupt("superblock sequence exhausted"))
    }

    /// Steps 2–4 of format §8: flushes the objects written so far, then writes and flushes the
    /// next superblock naming `head` and `refs`.
    pub(crate) fn publish(&mut self, head: Pointer, refs: Pointer, time: i64) -> Result<()> {
        let sequence = self.next_sequence()?;
        self.dev.flush()?;
        self.drain_quarantine();
        let sb = Superblock {
            sequence,
            head,
            refs,
            time,
            ..self.sb.clone()
        };
        // From here on a failure leaves the disk in either state: only a reopen can tell.
        self.poisoned = true;
        self.dev.write(sb.slot(), &sb.encode())?;
        if sb.sequence == 1 {
            self.dev.write(SUPERBLOCK_A, &[0; BLOCK_SIZE])?;
        }
        self.dev.flush()?;
        self.poisoned = false;
        self.sb = sb;
        Ok(())
    }

    /// The pending objects reachable from `root`; only pending trees and lists are read, since
    /// committed objects cannot point to new ones.
    fn pending_reachable(
        &mut self,
        root: &Pointer,
        pending: &[Pointer],
    ) -> Result<BTreeSet<Pointer>> {
        let pending: BTreeSet<Pointer> = pending.iter().copied().collect();
        let mut keep = BTreeSet::new();
        let mut stack = Vec::from([*root]);
        for p in &pending {
            if p.kind == Kind::Refs {
                stack.push(*p);
            }
        }
        while let Some(p) = stack.pop() {
            if !pending.contains(&p) || !keep.insert(p) {
                continue;
            }
            match p.kind {
                Kind::Tree => {
                    let t: Tree = self.read_object(&p)?;
                    stack.extend(t.entries.iter().map(|e| e.pointer));
                }
                Kind::ChunkList => {
                    let l: ChunkList = self.read_object(&p)?;
                    stack.extend(l.chunks);
                }
                _ => {}
            }
        }
        Ok(keep)
    }

    // ---- free map ----

    fn reset_space(&mut self) {
        let words = self.sb.total_blocks.div_ceil(64) as usize;
        self.used = alloc::vec![0; words];
        self.index.clear();
        self.quarantine.clear();
        self.used_count = 0;
        self.reserve_at = None;
        for b in [SUPERBLOCK_A, SUPERBLOCK_B] {
            self.set_used(b, true);
        }
    }

    fn is_used(&self, block: u64) -> bool {
        self.used[(block / 64) as usize] & (1 << (block % 64)) != 0
    }

    fn set_used(&mut self, block: u64, used: bool) {
        let w = &mut self.used[(block / 64) as usize];
        let bit = 1 << (block % 64);
        if (*w & bit != 0) != used {
            *w ^= bit;
            if used {
                self.used_count += 1;
            } else {
                self.used_count -= 1;
            }
        }
    }

    fn mark(&mut self, ptr: &Pointer, used: bool) {
        for i in 0..ptr.blocks() {
            self.set_used(ptr.block + i, used);
        }
    }

    /// Overwrites every free block with junk and returns how many it wrote, so that a test can
    /// show nothing reachable was counted as free.
    #[cfg(test)]
    pub(crate) fn scribble_free(&mut self) -> u64 {
        let mut n = 0;
        for b in 1..self.sb.total_blocks {
            if !self.is_used(b) {
                self.dev.write(b, &[0xee; BLOCK_SIZE]).unwrap();
                n += 1;
            }
        }
        self.dev.flush().unwrap();
        n
    }

    /// Marks every free block used except every `gap`-th one, so that a test sees a full volume
    /// whose free space is single-block holes. Nothing is written.
    #[cfg(test)]
    pub(crate) fn fragment(&mut self, gap: u64) {
        for b in 1..self.sb.total_blocks {
            if !self.is_used(b) && b % gap != 0 {
                self.set_used(b, true);
            }
        }
        self.reserve_at = None;
    }

    /// Where the next allocation search starts (tests use it to see the allocator wrap).
    #[cfg(test)]
    pub(crate) fn cursor(&self) -> u64 {
        self.cursor
    }

    /// Next-fit: the first run of `n` free blocks at or after the cursor, wrapping once.
    /// Ordinary writes leave a run of [`GC_RESERVE`] blocks free, so that GC can always write
    /// the `Refs` that frees space (format §9).
    fn allocate(&mut self, n: u64) -> Option<u64> {
        let total = self.sb.total_blocks;
        let reserve = if self.use_reserve { 0 } else { GC_RESERVE };
        if self.free_blocks() < n + reserve {
            return None;
        }
        // The reserve is a contiguous run, so fragmentation cannot eat it: ordinary writes keep
        // out of it. It is a run of GC_RESERVE blocks, or the longest free run when GC freed
        // only shorter holes. A refs update keeps out of it too when it can; if it had to use
        // it, the next write picks a new one, and the old `Refs` it replaced is a free run of
        // its own size by then, so an update that does not grow `Refs` always fits again.
        let window = match self.reserve_at {
            Some((r, len)) if (r..r + len).all(|b| !self.is_used(b)) => Some((r, len)),
            _ => self.longest_run(GC_RESERVE),
        };
        self.reserve_at = window;
        let start = self.cursor.clamp(1, total);
        let search = |s: &Self, avoid: Option<(u64, u64)>| {
            s.find_run(start, total, n, avoid)
                .or_else(|| s.find_run(1, start.saturating_add(n - 1).min(total), n, avoid))
        };
        let found = match search(self, window) {
            Some(b) => b,
            None if self.use_reserve => {
                self.reserve_at = None;
                search(self, None)?
            }
            None => return None,
        };
        self.cursor = found + n;
        Some(found)
    }

    /// The first free run of `cap` blocks, or else the longest one: (start, length).
    pub(crate) fn longest_run(&self, cap: u64) -> Option<(u64, u64)> {
        let mut best: Option<(u64, u64)> = None;
        let mut run = 0;
        for b in 1..self.sb.total_blocks {
            if self.is_used(b) {
                run = 0;
                continue;
            }
            run += 1;
            if best.is_none_or(|(_, len)| run > len) {
                best = Some((b + 1 - run, run));
                if run == cap {
                    break;
                }
            }
        }
        best
    }

    /// The first run of `n` free blocks in `from..to`, outside the reserve window `avoid`.
    fn find_run(&self, from: u64, to: u64, n: u64, avoid: Option<(u64, u64)>) -> Option<u64> {
        let mut run = 0;
        let mut b = from;
        while b < to {
            if self.is_used(b) || avoid.is_some_and(|(r, len)| (r..r + len).contains(&b)) {
                run = 0;
            } else {
                run += 1;
                if run == n {
                    return Some(b + 1 - n);
                }
            }
            b += 1;
        }
        None
    }
}

pub(crate) fn meta(e: &Entry) -> Metadata {
    Metadata {
        kind: e.kind,
        size: e.size,
        mtime: e.mtime,
    }
}

/// A set of changes that becomes one commit, or nothing (format §8).
///
/// Dropping a transaction without [`commit`](Self::commit) aborts it: the blocks it wrote are
/// free again and the head is unchanged.
pub struct Transaction<'s, D: BlockDevice> {
    pub(crate) store: &'s mut Store<D>,
    pub(crate) root: Dir,
    pub(crate) time: i64,
    pub(crate) pending: Vec<Pointer>,
}

impl<D: BlockDevice> Transaction<'_, D> {
    /// Commits every change as one commit and returns its pointer.
    pub fn commit(self, meta: &CommitMeta) -> Result<Pointer> {
        self.commit_within(meta, u64::MAX)
    }

    /// Like [`Transaction::commit`], but fails with [`Error::OverLimit`], publishing nothing
    /// and freeing every block it wrote, if the commit would allocate more than
    /// `max_new_bytes` (its [`Commit::new_bytes`](crate::format::Commit::new_bytes), exact, as
    /// counted before publishing). A service charging storage uses it to hold a writer to the
    /// room it has left.
    pub fn commit_within(mut self, meta: &CommitMeta, max_new_bytes: u64) -> Result<Pointer> {
        let mut written = Vec::new();
        let mut result = path::write_dir(self.store, &self.root, &mut written);
        if result == Err(Error::NoSpace) {
            // Trees written so far are unreferenced too: reclaim them with the rest and retry.
            self.pending.append(&mut written);
            self.reclaim()?;
            result = path::write_dir(self.store, &self.root, &mut written);
        }
        let mut pending = core::mem::take(&mut self.pending);
        pending.append(&mut written);
        let root = match result {
            Ok(r) => r,
            Err(e) => {
                self.store.release(&pending);
                return Err(e);
            }
        };
        let parent = Some(self.store.sb.head);
        let time = self.time;
        self.store
            .finish_commit_within(root, parent, &mut pending, meta, time, max_new_bytes)
    }

    /// Drops every change.
    pub fn abort(self) {}
}

impl<D: BlockDevice> Drop for Transaction<'_, D> {
    fn drop(&mut self) {
        let pending = core::mem::take(&mut self.pending);
        self.store.release(&pending);
    }
}
