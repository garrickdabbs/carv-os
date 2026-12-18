//! The history API (P5.4): commits by ID, `log` of a path, reads at any retained commit, undo
//! as a forward commit, snapshots, the retention policy and GC (format §6.3, §6.4, §9).
//!
//! History is append-only. Undo and restore write a new commit whose tree holds an older
//! version; snapshots, the policy and GC only replace the `Refs` object through a
//! superblock-only update. GC drops commits by grafting the kept ones over them, and the blocks
//! that only dropped commits reached become free because free space is whatever the new
//! superblock cannot reach.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use crate::device::BlockDevice;
use crate::error::{Error, Result};
use crate::format::{
    BLOCK_SIZE, Commit, Entry, EntryKind, Graft, Id, Kind, MAX_PAYLOAD, MAX_SNAPSHOT_NAME,
    MAX_SNAPSHOTS, Object, POINTER_BYTES, Pointer, Refs, Snapshot, valid_name,
};
use crate::path;
use crate::store::{CommitMeta, DirEntry, Metadata, Store, meta};

/// Seconds in a UTC day, for the daily retention tier.
const DAY: i64 = 86_400;

/// Most bytes one snapshot entry takes in `Refs`: name length, a 64-byte name, the commit
/// pointer, the time. A snapshot needs no graft room of its own: it names a retained commit,
/// whose graft, if it has one, `Refs` already holds.
const SNAPSHOT_ROOM: usize = 1 + MAX_SNAPSHOT_NAME + POINTER_BYTES + 8;

/// Blocks of the largest object.
const MAX_OBJECT_BLOCKS: u64 = (MAX_PAYLOAD / BLOCK_SIZE) as u64;

/// Bytes of one graft in `Refs`: the commit ID and the parent pointer.
const GRAFT_BYTES: usize = 32 + POINTER_BYTES;

/// One commit in a [`Store::log`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    /// The commit's pointer; its `id` names the commit in every other history call.
    pub commit: Pointer,
    /// The commit itself: time, principal, program, budget, bytes and message.
    pub info: Commit,
    /// What the path was after this commit; `None` when the commit removed it.
    pub meta: Option<Metadata>,
}

/// What [`Store::gc`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GcStats {
    /// Commits still in history.
    pub kept: usize,
    /// Commits dropped from history.
    pub dropped: usize,
    /// Blocks that became free.
    pub freed_blocks: u64,
}

/// A path's state in one commit, as `log` compares it: the entry's kind, object, size and
/// mtime, or `None` when the path does not exist.
type PathState = Option<(EntryKind, Id, u64, i64)>;

impl<D: BlockDevice> Store<D> {
    /// The retained commit with this ID: the head, a snapshot, or any commit history still
    /// reaches. Commits GC dropped, and IDs of anything else, are [`Error::NotFound`].
    pub fn commit(&mut self, id: &Id) -> Result<(Pointer, Commit)> {
        // A failed rebuild leaves the index half filled: it would call retained commits absent.
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        // Every reachable object is in the dedup index (format §10), and an ID names one kind.
        let ptr = match self.index.get(id) {
            Some(e) if e.ptr.kind == Kind::Commit => e.ptr,
            _ => return Err(Error::NotFound),
        };
        let c = if ptr == self.sb.head {
            self.head_commit.clone()
        } else {
            self.read_object(&ptr)?
        };
        Ok((ptr, c))
    }

    /// The commit's parent as history sees it: the graft GC wrote for it, if any (format §6.4).
    pub fn effective_parent(&self, commit: &Pointer, c: &Commit) -> Option<Pointer> {
        self.refs.effective_parent(&commit.id, c)
    }

    /// Walks the history from the head, newest first, calling `f` with each commit until it
    /// returns `false`.
    pub(crate) fn walk_history(
        &mut self,
        mut f: impl FnMut(&mut Self, &Pointer, &Commit) -> Result<bool>,
    ) -> Result<()> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        let mut ptr = self.sb.head;
        let mut c = self.head_commit.clone();
        let mut seen = BTreeSet::new();
        loop {
            // Content addressing rules out a loop of real parents, but grafts could make one.
            if !seen.insert(ptr.id) {
                return Err(Error::Corrupt("history loops"));
            }
            if !f(self, &ptr, &c)? {
                return Ok(());
            }
            match self.effective_parent(&ptr, &c) {
                Some(p) => {
                    c = self.read_object(&p)?;
                    ptr = p;
                }
                None => return Ok(()),
            }
        }
    }

    /// The newest commit made at or before `time` (Unix seconds), for `undo --before`; `None`
    /// when history starts later.
    pub fn commit_before(&mut self, time: i64) -> Result<Option<Pointer>> {
        let mut found = None;
        self.walk_history(|_, ptr, c| {
            if c.time <= time {
                found = Some(*ptr);
                return Ok(false);
            }
            Ok(true)
        })?;
        Ok(found)
    }

    /// The commits that changed `path` (created, rewrote, retouched or removed it), newest
    /// first, at most `limit` of them. For the root (`""` or `"/"`) that is every commit that
    /// changed anything, and its metadata carries the commit's time. History ends where GC cut
    /// it, so the oldest retained commit counts as a change when the path exists there.
    ///
    /// Changes are told apart by state, as format v1 records no list of the paths a commit
    /// touched: a commit counts when the path's object, size or mtime differs from the parent's.
    /// Rewriting a file with the same bytes within the same second it was last written is not
    /// a change.
    pub fn log(&mut self, path: &str, limit: usize) -> Result<Vec<LogEntry>> {
        self.log_page(path, 0, limit, None)
    }

    /// Like [`Store::log`], but leaves out the newest `skip` changes without keeping them, so a
    /// page deep in a long history costs the walk but no more memory than `limit` entries.
    /// With `after`, history ends at the newest commit made at or before that time: only
    /// changes made by later commits are listed (a capability minted at `after` sees nothing
    /// of what its path held before).
    pub fn log_page(
        &mut self,
        path: &str,
        skip: usize,
        limit: usize,
        after: Option<i64>,
    ) -> Result<Vec<LogEntry>> {
        let comps = path::parse(path)?;
        let mut out = Vec::new();
        if limit == 0 {
            return Ok(out);
        }
        let mut skipped = 0;
        // Each commit's state is compared with its parent's, read on the next step.
        let mut newer: Option<(Pointer, Commit, PathState)> = None;
        self.walk_history(|s, ptr, c| {
            let state = s.path_state(&c.root, &comps)?;
            if let Some((p, info, st)) = newer.take()
                && st != state
            {
                if skipped < skip {
                    skipped += 1;
                } else {
                    let meta = st.map(|st| state_meta(st, &info, comps.is_empty()));
                    out.push(LogEntry {
                        commit: p,
                        info,
                        meta,
                    });
                    if out.len() == limit {
                        return Ok(false);
                    }
                }
            }
            if after.is_some_and(|t| c.time <= t) {
                // The floor: compared against, never listed (`newer` stays empty).
                return Ok(false);
            }
            newer = Some((*ptr, c.clone(), state));
            Ok(true)
        })?;
        if out.len() < limit
            && skipped == skip
            && let Some((p, info, Some(st))) = newer
        {
            let meta = Some(state_meta(st, &info, comps.is_empty()));
            out.push(LogEntry {
                commit: p,
                info,
                meta,
            });
        }
        Ok(out)
    }

    /// What `comps` names below the tree `root`; the root's mtime is left 0 so that only its
    /// tree decides whether it changed.
    fn path_state(&mut self, root: &Pointer, comps: &[&str]) -> Result<PathState> {
        if comps.is_empty() {
            return Ok(Some((EntryKind::Dir, root.id, 0, 0)));
        }
        match self.lookup_in_tree(root, comps) {
            Ok(e) => Ok(Some((e.kind, e.pointer.id, e.size, e.mtime))),
            Err(Error::NotFound | Error::NotADirectory) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The entry for `path` in `commit`; `None` for the root, [`Error::NotFound`] when the path
    /// did not exist then.
    pub(crate) fn entry_at(&mut self, path: &str, commit: &Id) -> Result<(Commit, Option<Entry>)> {
        let comps = path::parse(path)?;
        let (_, c) = self.commit(commit)?;
        if comps.is_empty() {
            return Ok((c, None));
        }
        let e = self.lookup_in_tree(&c.root, &comps)?;
        Ok((c, Some(e)))
    }

    /// Contents of the file at `path` as of the retained commit `commit`.
    pub fn read_at(&mut self, path: &str, commit: &Id) -> Result<Vec<u8>> {
        match self.entry_at(path, commit)? {
            (_, None) => Err(Error::IsADirectory),
            (_, Some(e)) => self.read_file_entry(&e),
        }
    }

    /// Metadata of `path` as of the retained commit `commit`.
    pub fn stat_at(&mut self, path: &str, commit: &Id) -> Result<Metadata> {
        Ok(match self.entry_at(path, commit)? {
            (c, None) => Metadata {
                kind: EntryKind::Dir,
                size: 0,
                mtime: c.time,
            },
            (_, Some(e)) => meta(&e),
        })
    }

    /// Entries of the directory at `path` as of the retained commit `commit`.
    pub fn list_at(&mut self, path: &str, commit: &Id) -> Result<Vec<DirEntry>> {
        let tree = match self.entry_at(path, commit)? {
            (c, None) => c.root,
            (_, Some(e)) if e.kind == EntryKind::Dir => e.pointer,
            (_, Some(_)) => return Err(Error::NotADirectory),
        };
        self.list_tree(&tree)
    }

    /// Undoes the last change to `path` as a new commit at `time`: the path goes back to what
    /// it was before the newest commit that changed it (removed again if that commit created
    /// it). Undo is itself a change, so undoing twice puts the change back. History is never
    /// rewritten. [`Error::NotFound`] when the path has no change to undo, also when the newest
    /// change is the oldest commit GC kept: what came before it is gone.
    pub fn undo(&mut self, path: &str, time: i64, meta: &CommitMeta) -> Result<Pointer> {
        let last = self.log(path, 1)?.pop().ok_or(Error::NotFound)?;
        let before = self.effective_parent(&last.commit, &last.info);
        if before.is_none() && last.info.parent.is_some() {
            return Err(Error::NotFound);
        }
        let mut tx = self.begin(time)?;
        match before {
            Some(p) => tx.restore(path, &p.id)?,
            // The first commit of the volume made the path: before it there was nothing.
            None => tx.remove_tree(path)?,
        }
        tx.commit(meta)
    }

    // ---- refs: snapshots, policy, GC ----

    /// Names the retained commit `commit` (the head when `None`) as snapshot `name`, which keeps
    /// it and everything it reaches until the snapshot is deleted. Names are 1–64 bytes with no
    /// `/` or NUL; [`Error::AlreadyExists`] when the name is taken.
    pub fn snapshot(&mut self, name: &str, commit: Option<&Id>, time: i64) -> Result<()> {
        if name.len() > MAX_SNAPSHOT_NAME {
            return Err(Error::TooLong);
        }
        if !valid_name(name) {
            return Err(Error::InvalidName);
        }
        let ptr = match commit {
            Some(id) => self.commit(id)?.0,
            None => self.sb.head,
        };
        let mut refs = self.refs.clone();
        let at = match refs
            .snapshots
            .binary_search_by(|s| s.name.as_bytes().cmp(name.as_bytes()))
        {
            Ok(_) => return Err(Error::AlreadyExists),
            Err(i) => i,
        };
        if refs.snapshots.len() >= MAX_SNAPSHOTS {
            return Err(Error::TooManySnapshots);
        }
        refs.snapshots.insert(
            at,
            Snapshot {
                name: String::from(name),
                commit: ptr,
                time,
            },
        );
        self.commit_refs(refs, time, Rebuild::No)
    }

    /// Deletes snapshot `name`. What only it kept (commits GC dropped already) is free again.
    pub fn delete_snapshot(&mut self, name: &str, time: i64) -> Result<()> {
        let mut refs = self.refs.clone();
        let at = refs
            .snapshots
            .binary_search_by(|s| s.name.as_bytes().cmp(name.as_bytes()))
            .map_err(|_| Error::NotFound)?;
        refs.snapshots.remove(at);
        self.commit_refs(refs, time, Rebuild::Yes)
    }

    /// Sets the retention policy GC applies (format §6.4): keep every commit younger than
    /// `keep_all_secs`, then one per UTC day until `keep_daily_secs` old (0 = forever).
    pub fn set_retention(
        &mut self,
        keep_all_secs: u64,
        keep_daily_secs: u64,
        time: i64,
    ) -> Result<()> {
        let mut refs = self.refs.clone();
        refs.keep_all_secs = keep_all_secs;
        refs.keep_daily_secs = keep_daily_secs;
        // Same size as the old `Refs`, which is freed at once: the reserve is only borrowed,
        // so a full volume can still be given a shorter policy and then collected.
        self.commit_refs(refs, time, Rebuild::NoButReserve)
    }

    /// Applies the retention policy at time `now` (format §9). It keeps the head, every
    /// snapshot's commit, every commit younger than `keep_all_secs`, and of older ones the newest
    /// of each UTC day while it is younger than `keep_daily_secs` (or forever when that is 0).
    /// Kept commits are grafted over the dropped ones, and the blocks that only dropped commits
    /// reached are free once the new `Refs` is committed. Nothing reachable is ever freed: free
    /// space is recomputed from what the new superblock reaches.
    pub fn gc(&mut self, now: i64) -> Result<GcStats> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        let graph = self.commit_graph()?;
        let (keep, thin) = retained(&graph, &self.refs, self.sb.head, now);
        let mut refs = self.refs.clone();
        // `Refs` must fit in one object with room for all MAX_SNAPSHOTS snapshot entries at
        // their largest, so taking, renaming or recreating one never fails for size. On a
        // nearly full volume whose free space is in short runs, it must also fit in half of the
        // longest run, so that the next update of the same size finds the other half (and the
        // one after that the run this `Refs` frees). If the policy keeps too much, the oldest
        // kept commits go first, the daily tier before the keep-all window, and no more than
        // needed; the head and the snapshots alone always fit in an object (format §12).
        let base = Refs {
            snapshots: Vec::new(),
            grafts: Vec::new(),
            ..refs.clone()
        }
        .encode()
        .len();
        let entries = Refs {
            grafts: Vec::new(),
            ..refs.clone()
        }
        .encode()
        .len()
            - base;
        // The object budget: one object, with room for the larger of the snapshots there are
        // and all MAX_SNAPSHOTS at their largest.
        let object_max = MAX_PAYLOAD
            .saturating_sub(base + entries.max(MAX_SNAPSHOTS * SNAPSHOT_ROOM))
            / GRAFT_BYTES;
        let keep = thin_to_fit(&graph, keep, &thin, object_max);
        refs.grafts = grafts(&graph, &keep);
        if refs.grafts == self.refs.grafts {
            // Nothing to drop and nothing to write, so the space budget does not apply.
            return Ok(GcStats {
                kept: graph.len(),
                dropped: 0,
                freed_blocks: 0,
            });
        }
        // The space budget, on a nearly full volume whose free space is in short runs.
        let room = self
            .longest_run(2 * MAX_OBJECT_BLOCKS)
            .map_or(0, |(_, len)| len);
        let mut max_grafts = object_max;
        let mut keep = keep;
        if room < 2 * MAX_OBJECT_BLOCKS {
            let space = (room / 2).max(1) as usize * BLOCK_SIZE;
            max_grafts = max_grafts.min(space.saturating_sub(base + entries) / GRAFT_BYTES);
            keep = thin_to_fit(&graph, keep, &thin, max_grafts);
            refs.grafts = grafts(&graph, &keep);
        }
        if refs.grafts.len() > max_grafts || refs.encode().len() > MAX_PAYLOAD {
            // The head and the snapshots alone need more: on a nearly full, fragmented volume
            // GC cannot write the `Refs` that would free space.
            return Err(Error::NoSpace);
        }
        let kept = keep.iter().filter(|k| **k).count();
        let mut stats = GcStats {
            kept,
            dropped: graph.len() - kept,
            freed_blocks: 0,
        };
        let used = self.used_blocks();
        self.commit_refs(refs, now, Rebuild::Yes)?;
        stats.freed_blocks = used.saturating_sub(self.used_blocks());
        Ok(stats)
    }

    /// Every commit reachable from the head and the snapshots, each with the index of its
    /// effective parent; the head first, then in discovery order (newest first along a chain).
    fn commit_graph(&mut self) -> Result<Vec<Node>> {
        let mut nodes: Vec<Node> = Vec::new();
        // Keyed by ID: two stored copies of one commit (a damaged copy rewritten) are one
        // commit to history, with one effective parent and at most one graft.
        let mut at: BTreeMap<Id, usize> = BTreeMap::new();
        let mut starts = Vec::from([self.sb.head]);
        starts.extend(self.refs.snapshots.iter().map(|s| s.commit));
        for start in starts {
            let mut ptr = start;
            let mut prev: Option<usize> = None;
            loop {
                if let Some(&i) = at.get(&ptr.id) {
                    if ptr != nodes[i].ptr {
                        // Another copy: note its raw parent, which decides whether this
                        // commit needs a graft (`Node::needs_graft`).
                        let copy: Commit = self.read_object(&ptr)?;
                        let n = &mut nodes[i];
                        if copy.parent != n.commit.parent && !n.other_parents.contains(&copy.parent)
                        {
                            n.other_parents.push(copy.parent);
                        }
                    }
                    if let Some(p) = prev {
                        nodes[p].parent = Some(i);
                    }
                    break;
                }
                let commit: Commit = if ptr == self.sb.head {
                    self.head_commit.clone()
                } else {
                    self.read_object(&ptr)?
                };
                let i = nodes.len();
                let next = self.effective_parent(&ptr, &commit);
                at.insert(ptr.id, i);
                nodes.push(Node {
                    ptr,
                    commit,
                    parent: None,
                    other_parents: Vec::new(),
                });
                if let Some(p) = prev {
                    nodes[p].parent = Some(i);
                }
                match next {
                    Some(n) => {
                        prev = Some(i);
                        ptr = n;
                    }
                    None => break,
                }
            }
        }
        // Grafts are the only way to make a loop. Each node is followed once: a walk that meets
        // a node of its own run has looped, one that meets an earlier run's node has not.
        let mut run_of = alloc::vec![usize::MAX; nodes.len()];
        for start in 0..nodes.len() {
            let mut p = Some(start);
            while let Some(j) = p {
                if run_of[j] == start {
                    return Err(Error::Corrupt("history loops"));
                }
                if run_of[j] != usize::MAX {
                    break;
                }
                run_of[j] = start;
                p = nodes[j].parent;
            }
        }
        Ok(nodes)
    }

    /// Commits a new `Refs` as a superblock-only update (format §6.4, §9). With
    /// [`Rebuild::Yes`] the free map is recomputed from the new reachable set, since commits may
    /// have dropped out; that and [`Rebuild::NoButReserve`] may use the GC reserve.
    fn commit_refs(&mut self, refs: Refs, time: i64, rebuild: Rebuild) -> Result<()> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        if refs == self.refs {
            return Ok(());
        }
        let old = self.sb.refs;
        let mut pending = Vec::new();
        // An update that frees space may use the reserve that ordinary writes leave.
        self.use_reserve = rebuild != Rebuild::No;
        let written = self.write_object(&refs, &mut pending);
        self.use_reserve = false;
        let result = written.and_then(|ptr| {
            let head = self.sb.head;
            self.publish(head, ptr, time)
        });
        if let Err(e) = result {
            if !self.poisoned {
                self.release(&pending);
            }
            return Err(e);
        }
        self.refs = refs;
        if rebuild == Rebuild::Yes {
            self.rebuild_space()
        } else {
            if old != self.sb.refs {
                // The old refs object was flushed long ago and `publish` has just emptied the
                // quarantine, so its block is free at once.
                self.forget(&[old]);
                self.drain_quarantine();
            }
            Ok(())
        }
    }

    /// Recomputes the free map and the dedup index from the current superblock (the open
    /// walk), keeping what this store already verified and where the allocator stands.
    fn rebuild_space(&mut self) -> Result<()> {
        let cursor = self.cursor;
        let old = core::mem::take(&mut self.index);
        if let Err(e) = self.walk() {
            // The free map is half rebuilt: only a reopen can be trusted.
            self.poisoned = true;
            return Err(e);
        }
        for (id, was) in old {
            if let Some(now) = self.index.get_mut(&id)
                && was.verified
                && now.ptr == was.ptr
                && now.stored == was.stored
            {
                now.verified = true;
            }
        }
        self.cursor = cursor;
        Ok(())
    }
}

/// A commit in GC's view of history.
struct Node {
    ptr: Pointer,
    commit: Commit,
    /// Index of the effective parent.
    parent: Option<usize>,
    /// The raw parents of other stored copies of this commit that differ from
    /// `commit.parent`. An ID hashes parent IDs, not block addresses, so copies of one commit
    /// can name different copies of its parent.
    other_parents: Vec<Option<Pointer>>,
}

impl Node {
    /// Whether this commit needs a graft to reach `want`: a graft applies to every copy (it is
    /// keyed by ID), so it is needed when any copy's raw parent is another pointer.
    fn needs_graft(&self, want: Option<Pointer>) -> bool {
        want != self.commit.parent || self.other_parents.iter().any(|p| *p != want)
    }
}

/// Whether a refs update can drop commits, so free space must be recomputed, and whether it
/// may use the GC reserve.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rebuild {
    /// Commits may drop out: rebuild, and use the reserve.
    Yes,
    /// Only the old `Refs` goes; it does not grow, so it may borrow the reserve.
    NoButReserve,
    /// Only the old `Refs` goes; ordinary allocation.
    No,
}

/// The metadata `log` reports for a path state; the root's mtime is the commit's time, as
/// [`Store::stat_at`] gives it.
fn state_meta(
    (kind, _, size, mtime): (EntryKind, Id, u64, i64),
    info: &Commit,
    root: bool,
) -> Metadata {
    Metadata {
        kind,
        size,
        mtime: if root { info.time } else { mtime },
    }
}

/// Gives up kept commits in `thin` order, as few as needed, until at most `max_grafts` grafts
/// remain. The graft count is tracked as commits drop: a dropped commit loses its graft, and the
/// kept commits right below it now reach down to its nearest kept ancestor instead.
fn thin_to_fit(
    graph: &[Node],
    mut keep: Vec<bool>,
    thin: &[usize],
    max_grafts: usize,
) -> Vec<bool> {
    let n = graph.len();
    // The nearest kept commit at or below each node (memoized walk down effective parents).
    let mut below: Vec<Option<Option<usize>>> = alloc::vec![None; n];
    for i in 0..n {
        let mut path = Vec::new();
        let mut at = graph[i].parent;
        let found = loop {
            match at {
                None => break None,
                Some(j) if keep[j] => break Some(j),
                Some(j) => {
                    if let Some(known) = below[j] {
                        break known;
                    }
                    path.push(j);
                    at = graph[j].parent;
                }
            }
        };
        for j in path {
            below[j] = Some(found);
        }
        below[i] = Some(found);
    }
    // For each kept commit: its nearest kept ancestor, and the kept commits that reach it.
    let mut nka: Vec<Option<usize>> = (0..n).map(|i| below[i].flatten()).collect();
    let mut kids: Vec<Vec<usize>> = alloc::vec![Vec::new(); n];
    let graft_of = |i: usize, nka: Option<usize>| graph[i].needs_graft(nka.map(|j| graph[j].ptr));
    let mut grafted = alloc::vec![false; n];
    let mut count = 0;
    for i in 0..n {
        if keep[i] {
            if let Some(j) = nka[i] {
                kids[j].push(i);
            }
            grafted[i] = graft_of(i, nka[i]);
            count += usize::from(grafted[i]);
        }
    }
    for &d in thin {
        if count <= max_grafts {
            break;
        }
        keep[d] = false;
        count -= usize::from(core::mem::take(&mut grafted[d]));
        let down = nka[d];
        for c in core::mem::take(&mut kids[d]) {
            if !keep[c] {
                continue;
            }
            nka[c] = down;
            let g = graft_of(c, down);
            count = count + usize::from(g) - usize::from(grafted[c]);
            grafted[c] = g;
            if let Some(j) = down {
                kids[j].push(c);
            }
        }
    }
    keep
}

/// The grafts that link each kept commit of `graph` to the nearest kept commit down its
/// effective chain, sorted by commit ID; none where that is its own parent.
fn grafts(graph: &[Node], keep: &[bool]) -> Vec<Graft> {
    let mut out = Vec::new();
    for (i, node) in graph.iter().enumerate() {
        if !keep[i] {
            continue;
        }
        let mut parent = node.parent;
        while let Some(j) = parent {
            if keep[j] {
                break;
            }
            parent = graph[j].parent;
        }
        let want = parent.map(|j| graph[j].ptr);
        // Compared by pointer, not ID, over every copy: a raw parent that names another copy
        // of the same commit may be a block an earlier graft let go of, so the redirect must
        // stay. `thin_to_fit` counts by the same rule.
        if node.needs_graft(want) {
            out.push(Graft {
                commit: node.ptr.id,
                parent: want,
            });
        }
    }
    out.sort_by_key(|g| g.commit.0);
    // `Refs` holds one graft per commit ID; the graph has one node per ID, so this only
    // guards the format rule.
    out.dedup_by_key(|g| g.commit.0);
    out
}

/// Which commits of `graph` the policy in `refs` keeps at `now` (format §9), and the order in
/// which to give kept ones up if `Refs` would not fit: the daily tier oldest first, then the
/// keep-all window oldest first (never the head or a snapshot).
fn retained(graph: &[Node], refs: &Refs, head: Pointer, now: i64) -> (Vec<bool>, Vec<usize>) {
    let all_from = now.saturating_sub(i64::try_from(refs.keep_all_secs).unwrap_or(i64::MAX));
    let daily_from = if refs.keep_daily_secs == 0 {
        i64::MIN
    } else {
        now.saturating_sub(i64::try_from(refs.keep_daily_secs).unwrap_or(i64::MAX))
    };
    let snapshots: BTreeSet<Id> = refs.snapshots.iter().map(|s| s.commit.id).collect();
    let mut keep: Vec<bool> = graph
        .iter()
        .map(|n| n.ptr.id == head.id || snapshots.contains(&n.ptr.id) || n.commit.time >= all_from)
        .collect();
    // Of the older commits, the newest of each UTC day still in the daily window; on a tie the
    // one found first (nearer the head).
    let mut newest: BTreeMap<i64, usize> = BTreeMap::new();
    for (i, n) in graph.iter().enumerate() {
        let t = n.commit.time;
        if t >= all_from || t < daily_from {
            continue;
        }
        let best = newest.entry(t.div_euclid(DAY)).or_insert(i);
        if graph[*best].commit.time < t {
            *best = i;
        }
    }
    // Days in ascending order: oldest first.
    let mut thin = Vec::new();
    for i in newest.into_values() {
        if !keep[i] {
            keep[i] = true;
            thin.push(i);
        }
    }
    // Then the keep-all window, oldest first; never the head or a snapshot.
    let mut recent: Vec<usize> = (0..graph.len())
        .filter(|&i| {
            let n = &graph[i];
            n.commit.time >= all_from && n.ptr.id != head.id && !snapshots.contains(&n.ptr.id)
        })
        .collect();
    recent.sort_by_key(|&i| (graph[i].commit.time, core::cmp::Reverse(i)));
    thin.extend(recent);
    (keep, thin)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use proptest::prelude::*;

    fn node(i: usize, parent: Option<usize>, raw: Option<usize>) -> Node {
        let ptr = |j: usize| Pointer {
            id: Id([j as u8; 32]),
            block: j as u64,
            len: 1,
            kind: Kind::Commit,
        };
        Node {
            ptr: ptr(i),
            commit: Commit {
                root: ptr(200),
                parent: raw.map(ptr),
                time: 0,
                principal: 0,
                program: [0; 32],
                budget: 0,
                new_bytes: 0,
                message: String::new(),
            },
            parent,
            other_parents: Vec::new(),
        }
    }

    /// A commit with two stored copies (same ID, other blocks) is one commit: GC over a graph
    /// built from both copies writes one graft for it, and `Refs` stays valid.
    #[test]
    fn two_copies_of_a_commit_get_one_graft() {
        let mut s = Store::mkfs(
            crate::RamDevice::new(1024),
            crate::MkfsOptions {
                volume_id: [3; 16],
                time: 1_000,
            },
        )
        .unwrap();
        s.set_retention(0, 1, 1_000).unwrap();
        let mut ids = Vec::new();
        for t in [86_400 * 2, 86_400 * 3, 86_400 * 4] {
            let mut tx = s.begin(t).unwrap();
            tx.write_file("f", &[t as u8; 10]).unwrap();
            ids.push(tx.commit(&crate::CommitMeta::default()).unwrap());
        }
        // Store a second copy of the middle commit and name it in a snapshot, so the head's
        // chain reaches one copy and the snapshot the other.
        let middle: Commit = s.read_object(&ids[1]).unwrap();
        let mut pending = Vec::new();
        s.index.remove(&ids[1].id);
        let copy = s.write_object(&middle, &mut pending).unwrap();
        assert_eq!(copy.id, ids[1].id);
        assert_ne!(copy.block, ids[1].block);
        let mut refs = s.refs.clone();
        refs.snapshots.push(Snapshot {
            name: String::from("copy"),
            commit: copy,
            time: 0,
        });
        s.commit_refs(refs, 86_400 * 4, Rebuild::Yes).unwrap();
        let graph = s.commit_graph().unwrap();
        assert_eq!(graph.iter().filter(|n| n.ptr.id == copy.id).count(), 1);
        // GC keeps the head and the snapshot and drops what lies between and below.
        let stats = s.gc(86_400 * 10).unwrap();
        assert_eq!(stats.kept, 2);
        let mut ids_seen: Vec<Id> = s.refs.grafts.iter().map(|g| g.commit).collect();
        ids_seen.dedup();
        assert_eq!(ids_seen.len(), s.refs.grafts.len());
        let s = Store::open(s.into_device()).unwrap();
        assert!(!s.degraded());
    }

    /// A graft that redirects a commit to another copy of its own parent must survive GC: the
    /// raw parent's blocks may be free (and reused) by then.
    #[test]
    fn a_redirect_to_another_copy_survives_gc() {
        let mut s = Store::mkfs(
            crate::RamDevice::new(1024),
            crate::MkfsOptions {
                volume_id: [4; 16],
                time: 1_000,
            },
        )
        .unwrap();
        let mut ptrs = Vec::new();
        for t in [2_000, 3_000, 4_000] {
            let mut tx = s.begin(t).unwrap();
            tx.write_file("f", &[t as u8; 10]).unwrap();
            ptrs.push(tx.commit(&crate::CommitMeta::default()).unwrap());
        }
        // A second copy of the middle commit, and a graft that sends the head to it; the first
        // copy is then unreachable and its blocks get scribbled over.
        let middle: Commit = s.read_object(&ptrs[1]).unwrap();
        let mut pending = Vec::new();
        s.index.remove(&ptrs[1].id);
        let copy = s.write_object(&middle, &mut pending).unwrap();
        assert_ne!(copy.block, ptrs[1].block);
        let mut refs = s.refs.clone();
        refs.grafts = Vec::from([Graft {
            commit: ptrs[2].id,
            parent: Some(copy),
        }]);
        s.commit_refs(refs, 5_000, Rebuild::Yes).unwrap();
        assert!(s.scribble_free() > 0);
        // GC drops only the mkfs commit, so it writes new grafts; the redirect must stay.
        s.set_retention(4_000, 1, 5_000).unwrap();
        let stats = s.gc(6_000).unwrap();
        assert_eq!(stats.dropped, 1);
        assert!(
            s.refs
                .grafts
                .iter()
                .any(|g| g.commit == ptrs[2].id && g.parent == Some(copy))
        );
        let mut s = Store::open(s.into_device()).unwrap();
        assert!(!s.degraded());
        assert_eq!(s.read_at("f", &ptrs[0].id).unwrap(), [2_000u16 as u8; 10]);
    }

    /// Copies of one commit can name different copies of its parent (an ID hashes parent IDs,
    /// not blocks). When the head's copy already points where GC wants but a snapshot's copy
    /// does not, the graft must stay: the snapshot copy's raw parent may be reused blocks.
    #[test]
    fn a_graft_any_copy_needs_survives_gc() {
        let mut s = Store::mkfs(
            crate::RamDevice::new(1024),
            crate::MkfsOptions {
                volume_id: [5; 16],
                time: 1_000,
            },
        )
        .unwrap();
        let mut ptrs = Vec::new();
        for t in [2_000, 3_000, 4_000] {
            let mut tx = s.begin(t).unwrap();
            tx.write_file("f", &[t as u8; 10]).unwrap();
            ptrs.push(tx.commit(&crate::CommitMeta::default()).unwrap());
        }
        // A second copy of the oldest commit, and a second copy of the middle one whose raw
        // parent is that copy; a snapshot names the middle copy.
        let mut pending = Vec::new();
        let oldest: Commit = s.read_object(&ptrs[0]).unwrap();
        s.index.remove(&ptrs[0].id);
        let oldest_copy = s.write_object(&oldest, &mut pending).unwrap();
        let mut middle: Commit = s.read_object(&ptrs[1]).unwrap();
        assert_eq!(middle.parent, Some(ptrs[0]));
        middle.parent = Some(oldest_copy);
        s.index.remove(&ptrs[1].id);
        let middle_copy = s.write_object(&middle, &mut pending).unwrap();
        assert_eq!(middle_copy.id, ptrs[1].id);
        assert_ne!(middle_copy.block, ptrs[1].block);
        // A graft sends every copy of the middle commit to the first copy of the oldest, so
        // the second copy of the oldest is unreachable and gets scribbled over.
        let mut refs = s.refs.clone();
        refs.snapshots.push(Snapshot {
            name: String::from("copy"),
            commit: middle_copy,
            time: 0,
        });
        refs.grafts = Vec::from([Graft {
            commit: ptrs[1].id,
            parent: Some(ptrs[0]),
        }]);
        s.commit_refs(refs, 5_000, Rebuild::Yes).unwrap();
        assert!(s.scribble_free() > 0);
        // GC drops only the mkfs commit. The head's copy of the middle commit already names
        // the first copy of the oldest, but the snapshot's copy does not: the graft must stay.
        s.set_retention(4_000, 1, 5_000).unwrap();
        let stats = s.gc(6_000).unwrap();
        assert_eq!(stats.dropped, 1);
        assert!(
            s.refs
                .grafts
                .iter()
                .any(|g| g.commit == ptrs[1].id && g.parent == Some(ptrs[0]))
        );
        let mut s = Store::open(s.into_device()).unwrap();
        assert!(!s.degraded());
        assert_eq!(s.read_at("f", &ptrs[0].id).unwrap(), [2_000u16 as u8; 10]);
    }

    proptest! {
        /// `thin_to_fit` stops at the first prefix of the thinning order that fits, as dropping
        /// one commit after another and recounting the grafts each time would.
        #[test]
        fn thin_to_fit_drops_the_first_prefix_that_fits(
            n in 2..40usize,
            kept in prop::collection::vec(any::<bool>(), 40),
            grafted in prop::collection::vec(any::<bool>(), 40),
            order in Just(()).prop_perturb(|_, mut rng| {
                let mut v: Vec<usize> = (1..40).collect();
                for i in (1..v.len()).rev() {
                    v.swap(i, rng.random_range(0..=i));
                }
                v
            }),
            max in 0..20usize,
        ) {
            // A chain 0 → 1 → … → n-1 whose real parents sometimes skip (an earlier GC).
            let graph: Vec<Node> = (0..n)
                .map(|i| {
                    let p = (i + 1 < n).then_some(i + 1);
                    let raw = if grafted[i] { p.map(|p| p + 1) } else { p };
                    node(i, p, raw)
                })
                .collect();
            let mut keep: Vec<bool> = (0..n).map(|i| i == 0 || kept[i]).collect();
            keep[0] = true;
            let thin: Vec<usize> = order.into_iter().filter(|&i| i < n && keep[i]).collect();
            let got = thin_to_fit(&graph, keep.clone(), &thin, max);
            let mut want = keep;
            for &d in &thin {
                if grafts(&graph, &want).len() <= max {
                    break;
                }
                want[d] = false;
            }
            prop_assert_eq!(got, want);
        }
    }
}
