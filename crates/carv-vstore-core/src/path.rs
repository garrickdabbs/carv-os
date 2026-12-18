//! Paths and the in-memory directory tree of a transaction: create, read, list, rename and
//! delete. Directories a transaction touches are decoded into a [`Dir`]; untouched ones stay
//! as pointers. At commit the touched directories are written bottom-up, and unchanged ones
//! deduplicate to the trees they came from.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use crate::device::BlockDevice;
use crate::error::{Error, Result};
use crate::format::{
    CHUNK_SIZE, ChunkList, Entry, EntryKind, Id, Kind, MAX_FILE_SIZE, MAX_PATH_DEPTH, MAX_PAYLOAD,
    Pointer, Tree, file_pointer_shape, valid_name,
};
use crate::store::{DirEntry, Metadata, Store, Transaction};

/// Splits a path into names. A leading `/` is allowed; `""` and `"/"` name the root. Empty
/// components, `.` and `..` are refused: paths only ever lead downwards (format §6.2).
pub fn parse(path: &str) -> Result<Vec<&str>> {
    let path = path.strip_prefix('/').unwrap_or(path);
    if path.is_empty() {
        return Ok(Vec::new());
    }
    let comps: Vec<&str> = path.split('/').collect();
    if comps.len() > MAX_PATH_DEPTH {
        return Err(Error::PathTooDeep);
    }
    if !comps.iter().all(|c| valid_name(c)) {
        return Err(Error::InvalidName);
    }
    Ok(comps)
}

/// An entry of a [`Dir`]: as stored, or opened for change.
pub(crate) enum Child {
    Clean(Entry),
    Open(Box<Dir>),
}

/// A directory a transaction has opened.
pub(crate) struct Dir {
    entries: BTreeMap<String, Child>,
    mtime: i64,
    /// Encoded tree size, kept under [`MAX_PAYLOAD`].
    size: usize,
}

const TREE_HEADER: usize = 4;

impl Dir {
    fn empty(mtime: i64) -> Dir {
        Dir {
            entries: BTreeMap::new(),
            mtime,
            size: TREE_HEADER,
        }
    }

    pub(crate) fn load<D: BlockDevice>(
        store: &mut Store<D>,
        tree: &Pointer,
        mtime: i64,
    ) -> Result<Dir> {
        let t: Tree = store.read_object(tree)?;
        let mut d = Dir::empty(mtime);
        for e in t.entries {
            d.size += Entry::encoded_len(&e.name);
            d.entries.insert(e.name.clone(), Child::Clean(e));
        }
        Ok(d)
    }

    /// Checks that replacing `old` (if any) with `new` keeps the tree within one object.
    fn fits(&self, remove: Option<&str>, add: &str) -> Result<()> {
        let size = self.size - remove.map_or(0, Entry::encoded_len) + Entry::encoded_len(add);
        if size > MAX_PAYLOAD {
            return Err(Error::DirectoryFull);
        }
        Ok(())
    }

    fn insert(&mut self, name: &str, child: Child, time: i64) {
        if self.entries.insert(String::from(name), child).is_none() {
            self.size += Entry::encoded_len(name);
        }
        self.mtime = time;
    }

    fn take(&mut self, name: &str, time: i64) -> Option<Child> {
        let c = self.entries.remove(name)?;
        self.size -= Entry::encoded_len(name);
        self.mtime = time;
        Some(c)
    }
}

impl Child {
    fn kind(&self) -> EntryKind {
        match self {
            Child::Clean(e) => e.kind,
            Child::Open(_) => EntryKind::Dir,
        }
    }

    fn meta(&self) -> Metadata {
        match self {
            Child::Clean(e) => Metadata {
                kind: e.kind,
                size: e.size,
                mtime: e.mtime,
            },
            Child::Open(d) => Metadata {
                kind: EntryKind::Dir,
                size: 0,
                mtime: d.mtime,
            },
        }
    }
}

/// Opens the directory `comps` names below `dir` for change.
fn descend<'a, D: BlockDevice>(
    store: &mut Store<D>,
    dir: &'a mut Dir,
    comps: &[&str],
) -> Result<&'a mut Dir> {
    let Some((first, rest)) = comps.split_first() else {
        return Ok(dir);
    };
    let child = dir.entries.get_mut(*first).ok_or(Error::NotFound)?;
    if let Child::Clean(e) = child {
        if e.kind != EntryKind::Dir {
            return Err(Error::NotADirectory);
        }
        let opened = Dir::load(store, &e.pointer, e.mtime)?;
        *child = Child::Open(Box::new(opened));
    }
    match child {
        Child::Open(d) => descend(store, d, rest),
        Child::Clean(_) => Err(Error::NotADirectory),
    }
}

/// What a path names inside a transaction.
enum Found<'a> {
    Open(&'a Dir),
    Clean(Entry),
}

fn resolve<'a, D: BlockDevice>(
    store: &mut Store<D>,
    dir: &'a Dir,
    comps: &[&str],
) -> Result<Found<'a>> {
    let Some((first, rest)) = comps.split_first() else {
        return Ok(Found::Open(dir));
    };
    match dir.entries.get(*first).ok_or(Error::NotFound)? {
        Child::Open(d) => resolve(store, d, rest),
        Child::Clean(e) if rest.is_empty() => Ok(Found::Clean(e.clone())),
        Child::Clean(e) if e.kind == EntryKind::Dir => {
            store.lookup_in_tree(&e.pointer, rest).map(Found::Clean)
        }
        Child::Clean(_) => Err(Error::NotADirectory),
    }
}

/// Writes `dir` and every opened directory below it; returns the root tree's pointer.
pub(crate) fn write_dir<D: BlockDevice>(
    store: &mut Store<D>,
    dir: &Dir,
    pending: &mut Vec<Pointer>,
) -> Result<Pointer> {
    let mut entries = Vec::with_capacity(dir.entries.len());
    for (name, child) in &dir.entries {
        entries.push(match child {
            Child::Clean(e) => e.clone(),
            Child::Open(d) => Entry {
                name: name.clone(),
                kind: EntryKind::Dir,
                mtime: d.mtime,
                size: 0,
                pointer: write_dir(store, d, pending)?,
            },
        });
    }
    store.write_object(&Tree { entries }, pending)
}

/// Results of [`tree_too_deep`] by tree and remaining depth, so a subtree shared by many paths
/// is read once.
type DepthMemo = BTreeMap<(Pointer, usize), bool>;

/// Whether anything inside the directory `dir` lies more than `levels` levels below it.
fn open_dir_too_deep<D: BlockDevice>(
    store: &mut Store<D>,
    dir: &Dir,
    levels: usize,
    memo: &mut DepthMemo,
) -> Result<bool> {
    if dir.entries.is_empty() {
        return Ok(false);
    }
    if levels == 0 {
        return Ok(true);
    }
    for child in dir.entries.values() {
        let deep = match child {
            Child::Open(d) => open_dir_too_deep(store, d, levels - 1, memo)?,
            Child::Clean(e) if e.kind == EntryKind::Dir => {
                tree_too_deep(store, &e.pointer, levels - 1, memo)?
            }
            Child::Clean(_) => false,
        };
        if deep {
            return Ok(true);
        }
    }
    Ok(false)
}

/// [`open_dir_too_deep`] for a directory still on disk.
fn tree_too_deep<D: BlockDevice>(
    store: &mut Store<D>,
    tree: &Pointer,
    levels: usize,
    memo: &mut DepthMemo,
) -> Result<bool> {
    if let Some(&known) = memo.get(&(*tree, levels)) {
        return Ok(known);
    }
    let t: Tree = store.read_object(tree)?;
    let mut deep = false;
    if !t.entries.is_empty() {
        if levels == 0 {
            deep = true;
        } else {
            for e in &t.entries {
                if e.kind == EntryKind::Dir && tree_too_deep(store, &e.pointer, levels - 1, memo)? {
                    deep = true;
                    break;
                }
            }
        }
    }
    memo.insert((*tree, levels), deep);
    Ok(deep)
}

/// Adds every pointer the opened directories hold to `out`.
fn collect_live(dir: &Dir, out: &mut BTreeSet<Pointer>) {
    for child in dir.entries.values() {
        match child {
            Child::Clean(e) => {
                out.insert(e.pointer);
            }
            Child::Open(d) => collect_live(d, out),
        }
    }
}

fn split_last<'p, 'a>(comps: &'p [&'a str]) -> Result<(&'p [&'a str], &'a str)> {
    match comps.split_last() {
        Some((name, parent)) => Ok((parent, name)),
        None => Err(Error::InvalidRename),
    }
}

impl<D: BlockDevice> Transaction<'_, D> {
    /// Creates or replaces the file at `path` with `data`. Its directory must exist.
    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Result<()> {
        let comps = parse(path)?;
        let (parent, name) = split_last(&comps).map_err(|_| Error::IsADirectory)?;
        let time = self.time;
        let dir = descend(self.store, &mut self.root, parent)?;
        let existing = dir.entries.get(name);
        if existing.is_some_and(|c| c.kind() == EntryKind::Dir) {
            return Err(Error::IsADirectory);
        }
        dir.fits(existing.map(|_| name), name)?;
        let pointer = match self.store.write_file_data(data, &mut self.pending) {
            Err(Error::NoSpace) => {
                self.reclaim()?;
                self.store.write_file_data(data, &mut self.pending)?
            }
            r => r?,
        };
        debug_assert_eq!(
            file_pointer_shape(data.len() as u64),
            (pointer.kind, u64::from(pointer.len))
        );
        let entry = Entry {
            name: String::from(name),
            kind: EntryKind::File,
            mtime: time,
            size: data.len() as u64,
            pointer,
        };
        // `descend` again: the borrow of `dir` ended when the store was written to.
        let dir = descend(self.store, &mut self.root, parent)?;
        dir.insert(name, Child::Clean(entry), time);
        Ok(())
    }

    /// Adds `data` to the end of the file at `path` (created, like [`write_file`](Self::write_file),
    /// if it does not exist). Only the last chunk is read and rewritten, so the file's layout is
    /// the one writing the whole contents at once would give, without holding the file in memory.
    pub fn append_file(&mut self, path: &str, data: &[u8]) -> Result<()> {
        let comps = parse(path)?;
        let (parent, name) = split_last(&comps).map_err(|_| Error::IsADirectory)?;
        let existing = match resolve(self.store, &self.root, &comps) {
            Ok(Found::Open(_)) => return Err(Error::IsADirectory),
            Ok(Found::Clean(e)) if e.kind == EntryKind::Dir => return Err(Error::IsADirectory),
            Ok(Found::Clean(e)) => e,
            Err(Error::NotFound) => return self.write_file(path, data),
            Err(e) => return Err(e),
        };
        let size = existing
            .size
            .checked_add(data.len() as u64)
            .filter(|s| *s <= MAX_FILE_SIZE)
            .ok_or(Error::FileTooLarge)?;
        let pointer = match self.appended(&existing, data) {
            Err(Error::NoSpace) => {
                self.reclaim()?;
                self.appended(&existing, data)?
            }
            r => r?,
        };
        debug_assert_eq!(
            file_pointer_shape(size),
            (pointer.kind, u64::from(pointer.len))
        );
        let time = self.time;
        let entry = Entry {
            name: String::from(name),
            kind: EntryKind::File,
            mtime: time,
            size,
            pointer,
        };
        let dir = descend(self.store, &mut self.root, parent)?;
        dir.insert(name, Child::Clean(entry), time);
        Ok(())
    }

    /// Writes the data of `e`'s file with `data` added: its last chunk (or its only blob) plus
    /// `data`, cut into chunks again, and a new chunk list sharing every other chunk.
    fn appended(&mut self, e: &Entry, data: &[u8]) -> Result<Pointer> {
        let mismatch = Error::Corrupt("file size does not match its data");
        if e.pointer.kind == Kind::Blob {
            let mut all = self.store.read_blob(&e.pointer)?;
            if all.len() as u64 != e.size {
                return Err(mismatch);
            }
            all.extend_from_slice(data);
            return self.store.write_file_data(&all, &mut self.pending);
        }
        let list: ChunkList = self.store.read_object(&e.pointer)?;
        if list.chunks.iter().map(|c| u64::from(c.len)).sum::<u64>() != e.size {
            return Err(mismatch);
        }
        let Some((last, full)) = list.chunks.split_last() else {
            return Err(mismatch);
        };
        let mut tail = self.store.read_blob(last)?;
        tail.extend_from_slice(data);
        let mut chunks = full.to_vec();
        for c in tail.chunks(CHUNK_SIZE) {
            chunks.push(self.store.write_blob(c, &mut self.pending)?);
        }
        self.store
            .write_object(&ChunkList { chunks }, &mut self.pending)
    }

    /// Creates an empty directory at `path`. Its parent must exist.
    pub fn mkdir(&mut self, path: &str) -> Result<()> {
        let comps = parse(path)?;
        let (parent, name) = split_last(&comps).map_err(|_| Error::AlreadyExists)?;
        let time = self.time;
        let dir = descend(self.store, &mut self.root, parent)?;
        if dir.entries.contains_key(name) {
            return Err(Error::AlreadyExists);
        }
        dir.fits(None, name)?;
        dir.insert(name, Child::Open(Box::new(Dir::empty(time))), time);
        Ok(())
    }

    /// Removes the file or empty directory at `path`.
    pub fn remove(&mut self, path: &str) -> Result<()> {
        let comps = parse(path)?;
        let (parent, name) = split_last(&comps)?;
        let time = self.time;
        let dir = descend(self.store, &mut self.root, parent)?;
        let empty = match dir.entries.get(name).ok_or(Error::NotFound)? {
            Child::Clean(e) if e.kind == EntryKind::Dir => {
                // An empty tree is just its 4-byte entry count.
                e.pointer.len as usize == TREE_HEADER
            }
            Child::Clean(_) => true,
            Child::Open(d) => d.entries.is_empty(),
        };
        if !empty {
            return Err(Error::NotEmpty);
        }
        dir.take(name, time);
        Ok(())
    }

    /// Moves `from` to `to`. A file may replace a file; nothing may replace a directory, and a
    /// directory may not move below itself.
    pub fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let src = parse(from)?;
        let dst = parse(to)?;
        let (src_parent, src_name) = split_last(&src)?;
        let (dst_parent, dst_name) = split_last(&dst)?;
        if dst.len() > src.len() && dst.starts_with(&src) {
            return Err(Error::InvalidRename);
        }
        let time = self.time;
        let kind = descend(self.store, &mut self.root, src_parent)?
            .entries
            .get(src_name)
            .ok_or(Error::NotFound)?
            .kind();
        if src == dst {
            return Ok(());
        }
        // Moving a directory deeper must not push anything inside it past the depth limit.
        if kind == EntryKind::Dir && dst.len() > src.len() {
            let levels = MAX_PATH_DEPTH - dst.len();
            let src_dir = descend(self.store, &mut self.root, src_parent)?;
            let deep = match src_dir.entries.get(src_name) {
                Some(Child::Open(d)) => {
                    open_dir_too_deep(self.store, d, levels, &mut DepthMemo::new())?
                }
                Some(Child::Clean(e)) => {
                    let tree = e.pointer;
                    tree_too_deep(self.store, &tree, levels, &mut DepthMemo::new())?
                }
                None => return Err(Error::NotFound),
            };
            if deep {
                return Err(Error::PathTooDeep);
            }
        }
        let same_parent = src_parent == dst_parent;
        let dir = descend(self.store, &mut self.root, dst_parent)?;
        let replaced = match dir.entries.get(dst_name) {
            Some(c) if c.kind() == EntryKind::Dir || kind == EntryKind::Dir => {
                return Err(Error::AlreadyExists);
            }
            Some(_) => Some(dst_name),
            None => None,
        };
        let size = dir.size - replaced.map_or(0, Entry::encoded_len) + Entry::encoded_len(dst_name)
            - if same_parent {
                Entry::encoded_len(src_name)
            } else {
                0
            };
        if size > MAX_PAYLOAD {
            return Err(Error::DirectoryFull);
        }
        let child = descend(self.store, &mut self.root, src_parent)?
            .take(src_name, time)
            .ok_or(Error::NotFound)?;
        let child = match child {
            Child::Clean(mut e) => {
                e.name = String::from(dst_name);
                Child::Clean(e)
            }
            open => open,
        };
        descend(self.store, &mut self.root, dst_parent)?.insert(dst_name, child, time);
        Ok(())
    }

    /// Puts `path` back to what it was in the retained commit `commit` (P5.4): the file or
    /// whole directory tree as it was then, or no entry if it did not exist then. The root
    /// (`""` or `"/"`) restores the entire volume. The path's parent must exist now. Nothing is
    /// copied: the entry points at the old objects, which history keeps anyway.
    pub fn restore(&mut self, path: &str, commit: &Id) -> Result<()> {
        let comps = parse(path)?;
        let time = self.time;
        let (_, c) = self.store.commit(commit)?;
        if comps.is_empty() {
            self.root = Dir::load(self.store, &c.root, time)?;
            return Ok(());
        }
        let old = match self.store.lookup_in_tree(&c.root, &comps) {
            Ok(e) => Some(e),
            Err(Error::NotFound | Error::NotADirectory) => None,
            Err(e) => return Err(e),
        };
        let (parent, name) = split_last(&comps)?;
        let dir = descend(self.store, &mut self.root, parent)?;
        match old {
            None => {
                dir.take(name, time);
            }
            Some(e) => {
                dir.fits(dir.entries.contains_key(name).then_some(name), name)?;
                dir.insert(name, Child::Clean(e), time);
            }
        }
        Ok(())
    }

    /// Removes `path` with everything below it; the root becomes empty. History keeps the old
    /// contents, so this is what undoing the creation of a directory does.
    pub(crate) fn remove_tree(&mut self, path: &str) -> Result<()> {
        let comps = parse(path)?;
        let time = self.time;
        let Some((name, parent)) = comps.split_last() else {
            self.root = Dir::empty(time);
            return Ok(());
        };
        descend(self.store, &mut self.root, parent)?
            .take(name, time)
            .ok_or(Error::NotFound)?;
        Ok(())
    }

    /// Releases what this transaction wrote that nothing in it refers to any more (files
    /// overwritten or removed, the chunks of a write that failed), so the space can be reused.
    pub(crate) fn reclaim(&mut self) -> Result<()> {
        let mut live = BTreeSet::new();
        collect_live(&self.root, &mut live);
        let pending: BTreeSet<Pointer> = self.pending.iter().copied().collect();
        let lists: Vec<Pointer> = live
            .iter()
            .filter(|p| p.kind == Kind::ChunkList && pending.contains(*p))
            .copied()
            .collect();
        for l in lists {
            let list: ChunkList = self.store.read_object(&l)?;
            live.extend(list.chunks);
        }
        let (keep, dead): (Vec<Pointer>, Vec<Pointer>) =
            self.pending.iter().partition(|p| live.contains(*p));
        if !dead.is_empty() {
            self.store.release(&dead);
        }
        self.pending = keep;
        Ok(())
    }

    /// Contents of the file at `path`, as this transaction sees it.
    pub fn read_file(&mut self, path: &str) -> Result<Vec<u8>> {
        let comps = parse(path)?;
        match resolve(self.store, &self.root, &comps)? {
            Found::Open(_) => Err(Error::IsADirectory),
            Found::Clean(e) => self.store.read_file_entry(&e),
        }
    }

    /// Metadata of `path`, as this transaction sees it.
    pub fn stat(&mut self, path: &str) -> Result<Metadata> {
        let comps = parse(path)?;
        Ok(match resolve(self.store, &self.root, &comps)? {
            Found::Open(d) => Metadata {
                kind: EntryKind::Dir,
                size: 0,
                mtime: d.mtime,
            },
            Found::Clean(e) => Metadata {
                kind: e.kind,
                size: e.size,
                mtime: e.mtime,
            },
        })
    }

    /// Entries of the directory at `path`, sorted by name, as this transaction sees it.
    pub fn list(&mut self, path: &str) -> Result<Vec<DirEntry>> {
        let comps = parse(path)?;
        match resolve(self.store, &self.root, &comps)? {
            Found::Open(d) => Ok(d
                .entries
                .iter()
                .map(|(name, c)| DirEntry {
                    name: name.clone(),
                    meta: c.meta(),
                })
                .collect()),
            Found::Clean(e) if e.kind == EntryKind::Dir => self.store.list_tree(&e.pointer),
            Found::Clean(_) => Err(Error::NotADirectory),
        }
    }
}
