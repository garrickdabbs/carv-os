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
    Commit, Entry, EntryKind, Graft, Id, Kind, MAX_SNAPSHOT_NAME, Pointer, Refs, Snapshot,
    valid_name,
};
use crate::path;
use crate::store::{CommitMeta, DirEntry, Metadata, Store, meta};

/// Seconds in a UTC day, for the daily retention tier.
const DAY: i64 = 86_400;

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
    /// changed anything. History ends where GC cut it, so the oldest retained commit counts as
    /// a change when the path exists there.
    pub fn log(&mut self, path: &str, limit: usize) -> Result<Vec<LogEntry>> {
        let comps = path::parse(path)?;
        let mut out = Vec::new();
        if limit == 0 {
            return Ok(out);
        }
        // Each commit's state is compared with its parent's, read on the next step.
        let mut newer: Option<(Pointer, Commit, PathState)> = None;
        self.walk_history(|s, ptr, c| {
            let state = s.path_state(&c.root, &comps)?;
            if let Some((p, info, st)) = newer.take()
                && st != state
            {
                out.push(LogEntry {
                    commit: p,
                    info,
                    meta: st.map(|(kind, _, size, mtime)| Metadata { kind, size, mtime }),
                });
                if out.len() == limit {
                    return Ok(false);
                }
            }
            newer = Some((*ptr, c.clone(), state));
            Ok(true)
        })?;
        if out.len() < limit
            && let Some((p, info, Some((kind, _, size, mtime)))) = newer
        {
            out.push(LogEntry {
                commit: p,
                info,
                meta: Some(Metadata { kind, size, mtime }),
            });
        }
        Ok(out)
    }

    /// What `comps` names below the tree `root`.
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
    /// rewritten. [`Error::NotFound`] when the path has no change to undo.
    pub fn undo(&mut self, path: &str, time: i64, meta: &CommitMeta) -> Result<Pointer> {
        let last = self.log(path, 1)?.pop().ok_or(Error::NotFound)?;
        let before = self.effective_parent(&last.commit, &last.info);
        let mut tx = self.begin(time)?;
        match before {
            Some(p) => tx.restore(path, &p.id)?,
            // The change was the oldest commit history keeps: before it the path was absent.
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
        refs.snapshots.insert(
            at,
            Snapshot {
                name: String::from(name),
                commit: ptr,
                time,
            },
        );
        self.commit_refs(refs, time, false)
    }

    /// Deletes snapshot `name`. What only it kept (commits GC dropped already) is free again.
    pub fn delete_snapshot(&mut self, name: &str, time: i64) -> Result<()> {
        let mut refs = self.refs.clone();
        let at = refs
            .snapshots
            .binary_search_by(|s| s.name.as_bytes().cmp(name.as_bytes()))
            .map_err(|_| Error::NotFound)?;
        refs.snapshots.remove(at);
        self.commit_refs(refs, time, true)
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
        self.commit_refs(refs, time, false)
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
        let keep = retained(&graph, &self.refs, self.sb.head, now);
        let mut grafts = Vec::new();
        for (i, node) in graph.iter().enumerate() {
            if !keep[i] {
                continue;
            }
            // The nearest kept commit down this commit's effective chain.
            let mut parent = node.parent;
            while let Some(j) = parent {
                if keep[j] {
                    break;
                }
                parent = graph[j].parent;
            }
            let want = parent.map(|j| graph[j].ptr);
            if want != node.commit.parent {
                grafts.push(Graft {
                    commit: node.ptr.id,
                    parent: want,
                });
            }
        }
        grafts.sort_by_key(|g| g.commit.0);
        let kept = keep.iter().filter(|k| **k).count();
        let mut stats = GcStats {
            kept,
            dropped: graph.len() - kept,
            freed_blocks: 0,
        };
        let mut refs = self.refs.clone();
        refs.grafts = grafts;
        let used = self.used_blocks();
        self.commit_refs(refs, now, true)?;
        stats.freed_blocks = used.saturating_sub(self.used_blocks());
        Ok(stats)
    }

    /// Every commit reachable from the head and the snapshots, each with the index of its
    /// effective parent; the head first, then in discovery order (newest first along a chain).
    fn commit_graph(&mut self) -> Result<Vec<Node>> {
        let mut nodes: Vec<Node> = Vec::new();
        let mut at: BTreeMap<Pointer, usize> = BTreeMap::new();
        let mut starts = Vec::from([self.sb.head]);
        starts.extend(self.refs.snapshots.iter().map(|s| s.commit));
        for start in starts {
            let mut ptr = start;
            let mut prev: Option<usize> = None;
            loop {
                if let Some(&i) = at.get(&ptr) {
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
                at.insert(ptr, i);
                nodes.push(Node {
                    ptr,
                    commit,
                    parent: None,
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
        // Discovery order follows parents, so a loop would show as a parent seen earlier on
        // the same chain; grafts are the only way to make one.
        for (i, n) in nodes.iter().enumerate() {
            let mut seen = BTreeSet::from([i]);
            let mut p = n.parent;
            while let Some(j) = p {
                if !seen.insert(j) {
                    return Err(Error::Corrupt("history loops"));
                }
                p = nodes[j].parent;
            }
        }
        Ok(nodes)
    }

    /// Commits a new `Refs` as a superblock-only update (format §6.4, §9). With `rebuild`, the
    /// free map is recomputed from the new reachable set, since commits may have dropped out.
    fn commit_refs(&mut self, refs: Refs, time: i64, rebuild: bool) -> Result<()> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        if refs == self.refs {
            return Ok(());
        }
        let old = self.sb.refs;
        let mut pending = Vec::new();
        let result = self.write_object(&refs, &mut pending).and_then(|ptr| {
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
        if rebuild {
            self.rebuild_space()
        } else {
            if old != self.sb.refs {
                self.forget(&[old]);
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
}

/// Which commits of `graph` the policy in `refs` keeps at `now` (format §9).
fn retained(graph: &[Node], refs: &Refs, head: Pointer, now: i64) -> Vec<bool> {
    let all_from = now.saturating_sub(i64::try_from(refs.keep_all_secs).unwrap_or(i64::MAX));
    let daily_from = if refs.keep_daily_secs == 0 {
        i64::MIN
    } else {
        now.saturating_sub(i64::try_from(refs.keep_daily_secs).unwrap_or(i64::MAX))
    };
    let snapshots: BTreeSet<Pointer> = refs.snapshots.iter().map(|s| s.commit).collect();
    let mut keep: Vec<bool> = graph
        .iter()
        .map(|n| n.ptr == head || snapshots.contains(&n.ptr) || n.commit.time >= all_from)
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
    for i in newest.into_values() {
        keep[i] = true;
    }
    keep
}
