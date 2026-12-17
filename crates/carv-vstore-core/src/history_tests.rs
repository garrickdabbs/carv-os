//! P5.4 host tests: commits by ID, `log`, reads at older commits, undo and restore,
//! snapshots, the retention policy and GC, including a proptest that GC never frees anything a
//! retained commit reaches.

extern crate std;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use std::format;

use proptest::prelude::*;

use crate::crash::CrashDevice;
use crate::format::{self, Commit, MAX_SNAPSHOT_NAME};
use crate::*;

const T0: i64 = 1_797_379_200; // 2026-12-16 00:00:00 UTC
const DAY: i64 = 86_400;

fn fresh(blocks: u64) -> Store<RamDevice> {
    Store::mkfs(
        RamDevice::new(blocks),
        MkfsOptions {
            volume_id: [9; 16],
            time: T0,
        },
    )
    .unwrap()
}

fn by(msg: &str) -> CommitMeta {
    CommitMeta {
        principal: 1000,
        program: [0xcd; 32],
        budget: 4,
        message: String::from(msg),
    }
}

fn reopen<D: BlockDevice>(store: Store<D>) -> Store<D> {
    Store::open(store.into_device()).unwrap()
}

fn data(len: usize, seed: u8) -> Vec<u8> {
    let mut x = 0x51_7cc1_b727_220a_u64 ^ u64::from(seed);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// Commits one write of `path` at `time` and returns the commit's ID.
fn write<D: BlockDevice>(store: &mut Store<D>, time: i64, path: &str, bytes: &[u8]) -> Id {
    let mut tx = store.begin(time).unwrap();
    tx.write_file(path, bytes).unwrap();
    tx.commit(&by("write")).unwrap().id
}

/// Every commit in history, newest first.
fn chain<D: BlockDevice>(store: &mut Store<D>) -> Vec<(Pointer, Commit)> {
    let mut out = Vec::new();
    store
        .walk_history(|_, p, c| {
            out.push((*p, c.clone()));
            Ok(true)
        })
        .unwrap();
    out
}

/// path → contents (`None` for a directory) of the tree a commit holds.
type Tree = BTreeMap<String, Option<Vec<u8>>>;

fn tree_at<D: BlockDevice>(store: &mut Store<D>, commit: &Id) -> Result<Tree> {
    let mut out = Tree::new();
    let mut dirs = Vec::from([String::new()]);
    while let Some(dir) = dirs.pop() {
        for e in store.list_at(&dir, commit)? {
            let p = if dir.is_empty() {
                e.name.clone()
            } else {
                format!("{dir}/{}", e.name)
            };
            if e.meta.kind == EntryKind::Dir {
                out.insert(p.clone(), None);
                dirs.push(p);
            } else {
                let bytes = store.read_at(&p, commit)?;
                out.insert(p, Some(bytes));
            }
        }
    }
    Ok(out)
}

#[test]
fn commits_resolve_by_id_and_nothing_else_does() {
    let mut s = fresh(1024);
    let first = s.head().id;
    let second = write(&mut s, T0 + 1, "a", b"one");
    assert_eq!(s.commit(&second).unwrap().1.message, "write");
    let (ptr, c) = s.commit(&first).unwrap();
    assert_eq!(
        (ptr.kind, c.message.as_str(), c.parent),
        (Kind::Commit, "mkfs", None)
    );
    // A blob's or a tree's ID is not a commit.
    let blob = s.entry("a").unwrap().unwrap().pointer.id;
    assert_eq!(s.commit(&blob), Err(Error::NotFound));
    let root = s.head_commit().root.id;
    assert_eq!(s.commit(&root), Err(Error::NotFound));
    assert_eq!(s.commit(&Id([0x55; 32])), Err(Error::NotFound));
    // Reopening rebuilds the index from the reachable set.
    let mut s = reopen(s);
    assert_eq!(s.commit(&first).unwrap().0, ptr);
}

#[test]
fn log_lists_only_the_commits_that_changed_a_path() {
    let mut s = fresh(1024);
    let mut tx = s.begin(T0 + 10).unwrap();
    tx.mkdir("etc").unwrap();
    tx.write_file("etc/motd", b"v1").unwrap();
    let c1 = tx.commit(&by("create")).unwrap();
    let _other = write(&mut s, T0 + 20, "unrelated", b"x");
    let c2 = write(&mut s, T0 + 30, "etc/motd", b"v2 longer");
    // Same bytes, new mtime: still a change (it was rewritten).
    let c3 = write(&mut s, T0 + 40, "etc/motd", b"v2 longer");
    let mut tx = s.begin(T0 + 50).unwrap();
    tx.remove("etc/motd").unwrap();
    let c4 = tx.commit(&by("remove")).unwrap();
    // An empty commit changes nothing.
    s.begin(T0 + 60).unwrap().commit(&by("empty")).unwrap();

    let log = s.log("/etc/motd", usize::MAX).unwrap();
    let ids: Vec<Id> = log.iter().map(|e| e.commit.id).collect();
    assert_eq!(ids, [c4.id, c3, c2, c1.id]);
    assert_eq!(log[0].meta, None);
    assert_eq!(log[0].info.message, "remove");
    assert_eq!(
        log[2].meta,
        Some(Metadata {
            kind: EntryKind::File,
            size: 9,
            mtime: T0 + 30
        })
    );
    assert_eq!(
        (log[3].info.principal, log[3].info.program),
        (1000, [0xcd; 32])
    );
    assert_eq!(s.log("etc/motd", 2).unwrap().len(), 2);
    assert!(s.log("etc/motd", 0).unwrap().is_empty());
    // The directory changed with every change below it.
    assert_eq!(s.log("etc", usize::MAX).unwrap().len(), 4);
    // The root: every commit but the empty one, plus mkfs (the oldest, where "/" exists).
    let root = s.log("/", usize::MAX).unwrap();
    assert_eq!(root.len(), 6);
    // The root's metadata carries each commit's time, as `stat_at` does.
    for e in &root {
        assert_eq!(e.meta.unwrap().mtime, e.info.time);
        assert_eq!(e.meta, Some(s.stat_at("/", &e.commit.id).unwrap()));
    }
    assert_eq!(root.last().unwrap().info.message, "mkfs");
    // Pages skip without keeping what they skip and agree with the whole log, up to and
    // past its oldest entry.
    for skip in 0..=root.len() + 1 {
        for limit in 1..=3 {
            let page = s.log_page("/", skip, limit, None).unwrap();
            let want: Vec<_> = root.iter().skip(skip).take(limit).cloned().collect();
            assert_eq!(page, want, "skip {skip}, limit {limit}");
        }
    }
    // With a floor, only changes after it: none at or before c2's time, and c2 itself is the
    // state compared against.
    let t2 = s.commit(&c2).unwrap().1.time;
    let since: Vec<Id> = s
        .log_page("etc/motd", 0, usize::MAX, Some(t2))
        .unwrap()
        .iter()
        .map(|e| e.commit.id)
        .collect();
    assert_eq!(since, [c4.id, c3]);
    let page = s.log_page("etc/motd", 1, 5, Some(t2)).unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].commit.id, c3);
    assert!(
        s.log_page("etc/motd", 0, 5, Some(T0 + 1_000_000))
            .unwrap()
            .is_empty()
    );
    // A path that never existed has no history; a bad path is an error.
    assert!(s.log("nope", usize::MAX).unwrap().is_empty());
    assert_eq!(s.log("a/../b", 1), Err(Error::InvalidName));
}

#[test]
fn reads_at_older_commits() {
    let mut s = fresh(1024);
    let big = data(200_000, 1);
    let c1 = write(&mut s, T0 + 1, "f", &big);
    let c2 = write(&mut s, T0 + 2, "f", b"small");
    let mut tx = s.begin(T0 + 3).unwrap();
    tx.mkdir("d").unwrap();
    tx.write_file("d/g", b"g").unwrap();
    let c3 = tx.commit(&by("dir")).unwrap().id;
    let mut s = reopen(s);
    assert_eq!(s.read_at("f", &c1).unwrap(), big);
    assert_eq!(s.read_at("/f", &c2).unwrap(), b"small");
    assert_eq!(s.stat_at("f", &c1).unwrap().size, 200_000);
    assert_eq!(s.stat_at("f", &c2).unwrap().mtime, T0 + 2);
    assert_eq!(s.stat_at("/", &c3).unwrap().mtime, T0 + 3);
    assert_eq!(s.read_at("d/g", &c2), Err(Error::NotFound));
    assert_eq!(s.read_at("d", &c3), Err(Error::IsADirectory));
    assert_eq!(s.read_at("/", &c3), Err(Error::IsADirectory));
    assert_eq!(s.list_at("f", &c3), Err(Error::NotADirectory));
    let names: Vec<String> = s
        .list_at("", &c3)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, ["d", "f"]);
    assert_eq!(s.read_at("f", &Id([1; 32])), Err(Error::NotFound));
}

#[test]
fn commit_before_finds_the_state_at_a_time() {
    let mut s = fresh(1024);
    let c1 = write(&mut s, T0 + 100, "f", b"1");
    let c2 = write(&mut s, T0 + 200, "f", b"2");
    assert_eq!(s.commit_before(T0 + 150).unwrap().map(|p| p.id), Some(c1));
    assert_eq!(s.commit_before(T0 + 200).unwrap().map(|p| p.id), Some(c2));
    assert_eq!(
        s.commit_before(T0 + 99).unwrap().map(|p| p.id),
        Some(chain(&mut s).last().unwrap().0.id)
    );
    assert_eq!(s.commit_before(T0 - 1).unwrap(), None);
}

#[test]
fn undo_is_a_forward_commit() {
    let mut s = fresh(1024);
    write(&mut s, T0 + 1, "notes", b"draft");
    write(&mut s, T0 + 2, "notes", b"oops, overwritten");
    let before = chain(&mut s).len();
    let undo = s.undo("notes", T0 + 3, &by("undo")).unwrap();
    assert_eq!(s.read_file("notes").unwrap(), b"draft");
    assert_eq!(s.head(), undo);
    assert_eq!(chain(&mut s).len(), before + 1, "history only grows");
    // The undone version is still in history.
    let log = s.log("notes", usize::MAX).unwrap();
    assert_eq!(log.len(), 3);
    assert_eq!(
        s.read_at("notes", &log[1].commit.id).unwrap(),
        b"oops, overwritten"
    );
    // Undo is a change too: undoing it puts the overwrite back.
    s.undo("notes", T0 + 4, &by("redo")).unwrap();
    assert_eq!(s.read_file("notes").unwrap(), b"oops, overwritten");
    // Undoing a creation removes the file; then there is nothing left to undo but that.
    write(&mut s, T0 + 5, "new", b"n");
    s.undo("new", T0 + 6, &by("undo")).unwrap();
    assert_eq!(s.stat("new"), Err(Error::NotFound));
    assert_eq!(s.undo("never", T0 + 7, &by("undo")), Err(Error::NotFound));
    let mut s = reopen(s);
    assert_eq!(s.read_file("notes").unwrap(), b"oops, overwritten");
}

#[test]
fn undo_brings_back_a_removed_directory_tree() {
    let mut s = fresh(1024);
    let mut tx = s.begin(T0 + 1).unwrap();
    tx.mkdir("home").unwrap();
    tx.mkdir("home/alice").unwrap();
    tx.write_file("home/alice/a", b"a").unwrap();
    tx.write_file("home/alice/b", &data(70_000, 2)).unwrap();
    let made = tx.commit(&by("make")).unwrap().id;
    let mut tx = s.begin(T0 + 2).unwrap();
    tx.remove("home/alice/a").unwrap();
    tx.remove("home/alice/b").unwrap();
    tx.remove("home/alice").unwrap();
    tx.commit(&by("rm -r")).unwrap();
    let used = s.used_blocks();
    s.undo("home/alice", T0 + 3, &by("undo")).unwrap();
    let head = head_id(&s);
    assert_eq!(
        tree_at(&mut s, &head).unwrap(),
        tree_at(&mut s, &made).unwrap()
    );
    // Nothing was copied: only the new trees and the commit took blocks.
    assert!(
        s.used_blocks() - used <= 3,
        "{} new blocks",
        s.used_blocks() - used
    );
    // Undoing the creation of a whole tree removes it, contents and all.
    let mut tx = s.begin(T0 + 4).unwrap();
    tx.mkdir("tmp").unwrap();
    tx.write_file("tmp/x", b"x").unwrap();
    tx.commit(&by("tmp")).unwrap();
    s.undo("tmp", T0 + 5, &by("undo")).unwrap();
    assert_eq!(s.stat("tmp"), Err(Error::NotFound));
}

#[test]
fn restore_puts_a_path_or_the_volume_back() {
    let mut s = fresh(1024);
    let mut tx = s.begin(T0 + 1).unwrap();
    tx.mkdir("d").unwrap();
    tx.write_file("d/x", b"x1").unwrap();
    tx.write_file("y", b"y1").unwrap();
    let c1 = tx.commit(&by("one")).unwrap().id;
    let mut tx = s.begin(T0 + 2).unwrap();
    tx.write_file("d/x", b"x2").unwrap();
    tx.write_file("y", b"y2").unwrap();
    tx.write_file("z", b"z2").unwrap();
    let c2 = tx.commit(&by("two")).unwrap().id;
    // One file, then a file that did not exist then (it goes away), in one transaction.
    let mut tx = s.begin(T0 + 3).unwrap();
    tx.restore("d/x", &c1).unwrap();
    tx.restore("z", &c1).unwrap();
    assert_eq!(tx.read_file("d/x").unwrap(), b"x1");
    tx.commit(&by("restore")).unwrap();
    assert_eq!(s.read_file("y").unwrap(), b"y2");
    assert_eq!(s.stat("z"), Err(Error::NotFound));
    assert_eq!(
        s.stat("d/x").unwrap().mtime,
        T0 + 1,
        "the old version, old mtime and all"
    );
    // The whole volume.
    let mut tx = s.begin(T0 + 4).unwrap();
    tx.restore("/", &c1).unwrap();
    tx.commit(&by("revert")).unwrap();
    let head = head_id(&s);
    assert_eq!(
        tree_at(&mut s, &head).unwrap(),
        tree_at(&mut s, &c1).unwrap()
    );
    // The parent must exist now; the commit must be retained.
    let mut tx = s.begin(T0 + 5).unwrap();
    tx.remove("d/x").unwrap();
    tx.remove("d").unwrap();
    assert_eq!(tx.restore("d/x", &c2), Err(Error::NotFound));
    assert_eq!(tx.restore("y", &Id([3; 32])), Err(Error::NotFound));
    tx.restore("d", &c2).unwrap();
    assert_eq!(tx.read_file("d/x").unwrap(), b"x2");
    // A directory may replace a file and the other way round.
    tx.write_file("y2", b"").unwrap();
    tx.rename("y2", "y").unwrap();
    tx.commit(&by("mix")).unwrap();
}

#[test]
fn snapshots_name_commits_and_survive_reopen() {
    let mut s = fresh(1024);
    let c1 = write(&mut s, T0 + 1, "f", b"1");
    write(&mut s, T0 + 2, "f", b"2");
    s.snapshot("release-1", Some(&c1), T0 + 3).unwrap();
    s.snapshot("now", None, T0 + 3).unwrap();
    assert_eq!(s.snapshot("now", None, T0 + 4), Err(Error::AlreadyExists));
    assert_eq!(s.snapshot("", None, T0 + 4), Err(Error::InvalidName));
    assert_eq!(s.snapshot("a/b", None, T0 + 4), Err(Error::InvalidName));
    let long = "x".repeat(MAX_SNAPSHOT_NAME + 1);
    assert_eq!(s.snapshot(&long, None, T0 + 4), Err(Error::TooLong));
    s.snapshot(&long[1..], None, T0 + 4).unwrap();
    assert_eq!(
        s.snapshot("x", Some(&Id([2; 32])), T0 + 4),
        Err(Error::NotFound)
    );
    let head = s.head();
    let mut s = reopen(s);
    assert_eq!(s.head(), head, "a snapshot is not a commit");
    let snaps: Vec<(&str, Id, i64)> = s
        .refs()
        .snapshots
        .iter()
        .map(|x| (x.name.as_str(), x.commit.id, x.time))
        .collect();
    assert_eq!(
        snaps,
        [
            ("now", head.id, T0 + 3),
            ("release-1", c1, T0 + 3),
            (&long[1..], head.id, T0 + 4)
        ]
    );
    s.delete_snapshot("release-1", T0 + 5).unwrap();
    assert_eq!(s.delete_snapshot("release-1", T0 + 5), Err(Error::NotFound));
    let mut s = reopen(s);
    assert_eq!(s.refs().snapshots.len(), 2);
    // History still has the commit: only GC drops commits.
    assert_eq!(s.read_at("f", &c1).unwrap(), b"1");
}

#[test]
fn retention_policy_is_stored() {
    let mut s = fresh(1024);
    assert_eq!(
        (s.refs().keep_all_secs, s.refs().keep_daily_secs),
        (7 * 86_400, 90 * 86_400)
    );
    s.set_retention(3600, 0, T0 + 1).unwrap();
    let used = s.used_blocks();
    // The same policy again changes nothing, and the old refs object does not leak.
    s.set_retention(3600, 0, T0 + 2).unwrap();
    s.set_retention(7200, 0, T0 + 2).unwrap();
    assert_eq!(s.used_blocks(), used);
    let s = reopen(s);
    assert_eq!(
        (s.refs().keep_all_secs, s.refs().keep_daily_secs),
        (7200, 0)
    );
}

/// Builds a history with commits spread over many days: returns each commit's ID and time,
/// oldest first, and what each one held.
fn spread_history(s: &mut Store<RamDevice>, times: &[i64]) -> Vec<(Id, i64, Tree)> {
    let mut out = Vec::new();
    for (i, &t) in times.iter().enumerate() {
        let mut tx = s.begin(t).unwrap();
        tx.write_file("log", &data(5000 + i, i as u8)).unwrap();
        if i % 3 == 0 {
            tx.write_file(&format!("f{i}"), &data(9000, i as u8 ^ 0x80))
                .unwrap();
        }
        let id = tx.commit(&by("w")).unwrap().id;
        let tree = tree_at(s, &id).unwrap();
        out.push((id, t, tree));
    }
    out
}

#[test]
fn gc_keeps_the_policy_tiers_and_frees_the_rest() {
    let mut s = fresh(4096);
    s.set_retention(2 * DAY as u64, 10 * DAY as u64, T0)
        .unwrap();
    let now = T0 + 20 * DAY;
    // Two commits a day for 20 days (morning and evening), then a few in the last hour.
    let mut times = Vec::new();
    for d in 0..20 {
        times.push(T0 + d * DAY + 3600);
        times.push(T0 + d * DAY + 20 * 3600);
    }
    times.extend([now - 300, now - 200, now - 100]);
    let history = spread_history(&mut s, &times);
    let snap = history[2].0; // day 1, morning: older than the daily window
    s.snapshot("keep", Some(&snap), now).unwrap();
    let before = chain(&mut s).len();
    let free = s.free_blocks();
    let stats = s.gc(now).unwrap();

    let all_from = now - 2 * DAY;
    let daily_from = now - 10 * DAY;
    let expect: Vec<Id> = history
        .iter()
        .rev()
        .filter(|(id, t, _)| {
            *t >= all_from
                || *id == snap
                // Evening commits are the newest of their day.
                || (*t >= daily_from && (*t - T0) % DAY == 20 * 3600)
        })
        .map(|(id, _, _)| *id)
        .collect();
    let kept: Vec<Id> = chain(&mut s).iter().map(|(p, _)| p.id).collect();
    assert_eq!(kept, expect);
    assert_eq!(stats.kept, kept.len());
    assert_eq!(stats.dropped, before - kept.len());
    assert!(stats.freed_blocks > 0);
    assert_eq!(s.free_blocks() - free, stats.freed_blocks);
    // Dropped commits are gone; kept ones read back whole, also after a reopen.
    for (id, _, tree) in &history {
        if kept.contains(id) {
            assert_eq!(&tree_at(&mut s, id).unwrap(), tree);
        } else {
            assert_eq!(s.commit(id), Err(Error::NotFound));
        }
    }
    let free = s.free_blocks();
    let mut s = reopen(s);
    assert_eq!(s.free_blocks(), free, "the free map matches a fresh walk");
    assert_eq!(chain(&mut s).len(), kept.len());
    // GC again at the same time finds nothing more to do.
    let again = s.gc(now).unwrap();
    assert_eq!((again.dropped, again.freed_blocks), (0, 0));
    // Deleting the snapshot lets the next GC drop its commit.
    s.delete_snapshot("keep", now).unwrap();
    let stats = s.gc(now).unwrap();
    assert_eq!(stats.dropped, 1);
    assert_eq!(s.commit(&snap), Err(Error::NotFound));
}

#[test]
fn gc_with_daily_forever_and_the_head_always_kept() {
    let mut s = fresh(2048);
    s.set_retention(0, 0, T0).unwrap();
    let times: Vec<i64> = (0..12).map(|i| T0 + (i / 3) * DAY + i * 60).collect();
    let history = spread_history(&mut s, &times);
    s.gc(T0 + 100 * DAY).unwrap();
    let kept: Vec<i64> = chain(&mut s).iter().map(|(_, c)| c.time).collect();
    // The newest commit of each of the 4 days (the head is day 3's), plus mkfs's own day:
    // mkfs ran on day 0 too, so day 0 keeps only its newest.
    assert_eq!(kept, [times[11], times[8], times[5], times[2]]);
    assert_eq!(&tree_at(&mut s, &history[2].0).unwrap(), &history[2].2);
    // keep_all 0 and keep_daily 1 s: only the head survives.
    s.set_retention(0, 1, T0 + 100 * DAY).unwrap();
    s.gc(T0 + 100 * DAY).unwrap();
    let kept = chain(&mut s);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].0, s.head());
    let mut s = reopen(s);
    assert_eq!(tree_at(&mut s, &history[11].0).unwrap(), history[11].2);
    // History now starts at the head: its log is just that commit.
    assert_eq!(s.log("log", usize::MAX).unwrap().len(), 1);
    // What came before it is gone, so there is nothing to undo; the file stays.
    assert_eq!(
        s.undo("log", T0 + 100 * DAY, &by("undo")),
        Err(Error::NotFound)
    );
    assert_eq!(
        s.undo("/", T0 + 100 * DAY, &by("undo")),
        Err(Error::NotFound)
    );
    assert_eq!(
        s.read_file("log").unwrap(),
        history[11].2["log"].clone().unwrap()
    );
}

#[test]
fn gc_survives_a_crash_at_any_point() {
    let mk = |crash: Option<u64>| {
        let mut s = Store::mkfs(
            CrashDevice::with_seed(RamDevice::new(1024), 5),
            MkfsOptions {
                volume_id: [1; 16],
                time: T0,
            },
        )
        .unwrap();
        s.set_retention(0, 1, T0).unwrap();
        for i in 0..6 {
            write(&mut s, T0 + i * DAY, "f", &data(10_000, i as u8));
        }
        let start = s.dev.ops();
        if let Some(n) = crash {
            s.dev.crash_after(n);
        }
        let _ = s.gc(T0 + 10 * DAY);
        let ops = s.dev.ops() - start;
        (s.into_device(), ops)
    };
    let (_, total) = mk(None);
    let mut outcomes = [false; 2];
    for k in 0..=total {
        let (dev, _) = mk(Some(k));
        for seed in 0..4 {
            let mut s = Store::open(dev.crash_image(seed)).unwrap();
            assert!(!s.degraded());
            let n = chain(&mut s).len();
            assert!(n == 7 || n == 1, "{n} commits after a crash at {k}");
            outcomes[usize::from(n == 1)] = true;
            assert_eq!(s.read_file("f").unwrap(), data(10_000, 5));
            // The recovered volume takes commits and its free map is sound.
            write(&mut s, T0 + 11 * DAY, "g", &data(50_000, 9));
            let free = s.free_blocks();
            let s = reopen(s);
            assert_eq!(s.free_blocks(), free);
        }
    }
    assert_eq!(outcomes, [true, true]);
}

#[derive(Clone, Debug)]
enum HOp {
    /// Commit writes to some of 4 files after `gap` seconds.
    Commit {
        gap: u32,
        files: u8,
        seed: u8,
    },
    Snapshot(u8),
    DeleteSnapshot(u8),
    Undo(u8),
    Gc {
        gap: u32,
    },
}

fn hop() -> impl Strategy<Value = HOp> {
    prop_oneof![
        6 => (0..3 * DAY as u32, 1..16u8, any::<u8>())
            .prop_map(|(gap, files, seed)| HOp::Commit { gap, files, seed }),
        1 => (0..3u8).prop_map(HOp::Snapshot),
        1 => (0..3u8).prop_map(HOp::DeleteSnapshot),
        1 => (0..4u8).prop_map(HOp::Undo),
        2 => (0..2 * DAY as u32).prop_map(|gap| HOp::Gc { gap }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// P5.4's acceptance property: after any mix of commits, undos, snapshots and GCs, and
    /// with the freed space then overwritten by new data, every commit history still holds
    /// reads back exactly what it held when it was made, and a reopen agrees with the free map.
    #[test]
    fn gc_never_frees_what_retained_commits_reach(
        ops in prop::collection::vec(hop(), 1..40),
        keep_all in 0..4 * DAY as u64,
        keep_daily in prop::sample::select(alloc::vec![0, DAY as u64, 5 * DAY as u64]),
    ) {
        let mut s = fresh(2048);
        s.set_retention(keep_all, keep_daily, T0).unwrap();
        let mut now = T0;
        let mut trees: BTreeMap<Id, Tree> = BTreeMap::new();
        trees.insert(s.head().id, Tree::new());
        for op in &ops {
            match op {
                HOp::Commit { gap, files, seed } => {
                    now += i64::from(*gap);
                    let mut tx = s.begin(now).unwrap();
                    for f in 0..4u8 {
                        if files & (1 << f) != 0 {
                            let len = [0, 3000, 70_000, 9000][usize::from(f)];
                            tx.write_file(&format!("f{f}"), &data(len, seed ^ f)).unwrap();
                        }
                    }
                    let id = tx.commit(&by("c")).unwrap().id;
                    trees.insert(id, tree_at(&mut s, &id).unwrap());
                }
                HOp::Snapshot(n) => match s.snapshot(&format!("s{n}"), None, now) {
                    Ok(()) | Err(Error::AlreadyExists) => {}
                    Err(e) => panic!("snapshot: {e}"),
                },
                HOp::DeleteSnapshot(n) => match s.delete_snapshot(&format!("s{n}"), now) {
                    Ok(()) | Err(Error::NotFound) => {}
                    Err(e) => panic!("delete snapshot: {e}"),
                },
                HOp::Undo(f) => match s.undo(&format!("f{f}"), now, &by("undo")) {
                    Ok(p) => {
                        trees.insert(p.id, tree_at(&mut s, &p.id).unwrap());
                    }
                    Err(Error::NotFound) => {}
                    Err(e) => panic!("undo: {e}"),
                },
                HOp::Gc { gap } => {
                    now += i64::from(*gap);
                    s.gc(now).unwrap();
                }
            }
        }
        // The live free map must be what a fresh walk finds.
        let free = s.free_blocks();
        let mut s = reopen(s);
        prop_assert_eq!(s.free_blocks(), free);
        // New data goes into freed space, then junk over every block still counted free, so
        // anything wrongly freed gets clobbered.
        for i in 0..4u8 {
            let mut tx = s.begin(now).unwrap();
            match tx.write_file(&format!("fill{i}"), &data(60_000, i)) {
                Ok(()) | Err(Error::NoSpace) => {}
                Err(e) => panic!("fill: {e}"),
            }
            match tx.commit(&by("fill")) {
                Ok(_) | Err(Error::NoSpace) => {}
                Err(e) => panic!("fill: {e}"),
            }
        }
        let filled_free = s.free_blocks();
        prop_assert_eq!(s.scribble_free(), filled_free);
        let mut s = reopen(s);
        prop_assert_eq!(s.free_blocks(), filled_free);
        let history = chain(&mut s);
        for snap in &s.refs().snapshots.clone() {
            prop_assert!(history.iter().any(|(p, _)| *p == snap.commit));
        }
        for (p, c) in &history {
            if c.message == "fill" {
                continue;
            }
            let want = trees.get(&p.id).expect("history holds only commits the test made");
            prop_assert_eq!(&tree_at(&mut s, &p.id).unwrap(), want);
        }
    }
}

#[test]
fn refs_object_stays_one_object() {
    // The Refs decoder and encoder agree on a policy with snapshots and grafts.
    let mut s = fresh(2048);
    s.set_retention(0, 1, T0).unwrap();
    for i in 0..5 {
        write(&mut s, T0 + i * DAY, "f", &data(100, i as u8));
        s.snapshot(&format!("day{i}"), None, T0 + i * DAY).unwrap();
    }
    s.gc(T0 + 10 * DAY).unwrap();
    let refs = s.refs().clone();
    assert_eq!(refs.snapshots.len(), 5);
    assert!(!refs.grafts.is_empty());
    let s = reopen(s);
    assert_eq!(s.refs(), &refs);
}

fn head_id<D: BlockDevice>(s: &Store<D>) -> Id {
    s.head().id
}

#[test]
fn gc_frees_space_on_a_full_volume() {
    let mut s = fresh(600);
    s.set_retention(0, 1, T0).unwrap();
    // Empty commits, one block each, until ordinary writes find no room.
    let mut t = T0;
    loop {
        t += 60;
        match s.begin(t).unwrap().commit(&by("tick")) {
            Ok(_) => {}
            Err(Error::NoSpace) => break,
            Err(e) => panic!("{e}"),
        }
    }
    let ticks = chain(&mut s).len();
    assert!(ticks > 300, "{ticks} commits");
    assert!(s.free_blocks() <= 16, "only the GC reserve is left");
    assert_eq!(s.snapshot("x", None, t), Err(Error::NoSpace));
    let stats = s.gc(t).unwrap();
    assert_eq!(stats.kept, 1);
    assert!(stats.freed_blocks as usize >= ticks - 2);
    write(&mut s, t + 1, "f", &data(100_000, 1));
    let free = s.free_blocks();
    let s = reopen(s);
    assert_eq!(s.free_blocks(), free);
}

#[test]
fn gc_thins_the_daily_tier_when_refs_would_overflow() {
    let mut s = fresh(8192);
    s.set_retention(0, 0, T0).unwrap();
    // Two commits a day for 1000 days: keeping the newest of each day forever would need a
    // graft for every kept commit, 80 bytes each, more than one object holds.
    let days = 1000;
    for d in 0..days {
        for h in [1, 13] {
            s.begin(T0 + d * DAY + h * 3600)
                .unwrap()
                .commit(&by("t"))
                .unwrap();
        }
    }
    // A morning commit of day 6, which only the snapshot keeps.
    let early = chain(&mut s)[2 * days as usize - 13].0.id;
    s.snapshot("first-week", Some(&early), T0).unwrap();
    let stats = s.gc(T0 + days * DAY).unwrap();
    let kept = chain(&mut s);
    assert_eq!(stats.kept, kept.len());
    assert!(
        kept.len() > 600 && kept.len() < days as usize,
        "{} kept",
        kept.len()
    );
    assert!(format::Object::encode(s.refs()).len() <= format::MAX_PAYLOAD);
    // The head, the snapshot and the newest days survive; the oldest days went first.
    assert_eq!(kept[0].0, s.head());
    let snap = s.refs().snapshots[0].commit;
    assert!(kept.iter().any(|(p, _)| *p == snap));
    let daily: Vec<i64> = kept
        .iter()
        .map(|(_, c)| c.time)
        .filter(|t| (t - T0) % DAY == 13 * 3600)
        .collect();
    assert_eq!(daily.len(), kept.len() - 1);
    assert!(
        daily.windows(2).all(|w| w[0] - w[1] == DAY),
        "the newest days, without gaps"
    );
    let mut s = reopen(s);
    assert_eq!(s.refs().grafts.len(), stats.kept);
    // Thinning left room for every other snapshot the volume may take, with long names.
    for (i, (commit, _)) in kept.iter().enumerate().take(format::MAX_SNAPSHOTS).skip(1) {
        let name = format!("{i:064}");
        s.snapshot(&name, Some(&commit.id), T0 + days * DAY)
            .unwrap();
    }
    // Replacing the short name with a 64-byte one fits too.
    s.delete_snapshot("first-week", T0 + days * DAY).unwrap();
    s.snapshot(&"w".repeat(64), Some(&early), T0 + days * DAY)
        .unwrap();
    s.gc(T0 + days * DAY).unwrap();
    assert!(format::Object::encode(s.refs()).len() <= format::MAX_PAYLOAD);
}

#[test]
fn gc_thins_the_keep_all_window_when_it_is_sparse() {
    // Clocks that jump back and forth leave the commits the keep-all window protects spread
    // out, each needing a graft: too many for one object, so the oldest go too.
    let mut s = fresh(8192);
    s.set_retention(DAY as u64, 1, T0).unwrap();
    let now = T0 + 100 * DAY;
    for i in 0..2000 {
        let t = if i % 2 == 0 { now - 3600 + i } else { T0 + i };
        s.begin(t).unwrap().commit(&by("jumpy")).unwrap();
    }
    let stats = s.gc(now).unwrap();
    assert!(stats.kept > 100 && stats.kept < 1000, "{} kept", stats.kept);
    // No more was given up than needed: the grafts nearly fill their share of `Refs`.
    let max = (format::MAX_PAYLOAD - format::MAX_SNAPSHOTS * 121 - 22) / 80;
    assert!(
        s.refs().grafts.len() + 2 >= max,
        "{} of {max} grafts",
        s.refs().grafts.len()
    );
    assert!(format::Object::encode(s.refs()).len() <= format::MAX_PAYLOAD);
    let kept = chain(&mut s);
    assert_eq!(kept[0].0, s.head());
    // The newest of the protected commits are the ones left.
    // (The head, from the last, odd step, carries an old time and stays anyway.)
    let oldest = kept[1..].iter().map(|(_, c)| c.time).min().unwrap();
    assert!(oldest > now - 3600 + 2000 - 2 * kept.len() as i64 - 2);
    s.snapshot("after", None, now).unwrap();
    let s = reopen(s);
    assert_eq!(s.refs().snapshots.len(), 1);
}

#[test]
fn a_full_volume_can_take_a_shorter_policy() {
    let mut s = fresh(600);
    // The default policy keeps a week; fill the volume with commits from the last hour.
    let mut t = T0;
    loop {
        t += 1;
        match s.begin(t).unwrap().commit(&by("tick")) {
            Ok(_) => {}
            Err(Error::NoSpace) => break,
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(
        s.gc(t).unwrap().dropped,
        0,
        "everything is younger than a week"
    );
    s.set_retention(0, 1, t).unwrap();
    assert!(s.gc(t).unwrap().freed_blocks > 300);
    let free = s.free_blocks();
    let s = reopen(s);
    assert_eq!(s.free_blocks(), free);
}

#[test]
fn snapshots_are_capped() {
    let mut s = fresh(4096);
    for i in 0..format::MAX_SNAPSHOTS {
        s.snapshot(&format!("s{i}"), None, T0).unwrap();
    }
    assert_eq!(s.snapshot("s1", None, T0), Err(Error::AlreadyExists));
    assert_eq!(
        s.snapshot("one-more", None, T0),
        Err(Error::TooManySnapshots)
    );
    s.delete_snapshot("s0", T0).unwrap();
    s.snapshot("one-more", None, T0).unwrap();
}

#[test]
fn a_poisoned_store_answers_no_history_questions() {
    let mut s = fresh(1024);
    let c = write(&mut s, T0 + 1, "f", b"1");
    s.poisoned = true;
    assert_eq!(s.commit(&c), Err(Error::Poisoned));
    assert_eq!(s.read_at("f", &c), Err(Error::Poisoned));
    assert_eq!(s.log("f", 1), Err(Error::Poisoned));
    assert_eq!(s.gc(T0), Err(Error::Poisoned));
}

#[test]
fn gc_runs_on_a_full_and_fragmented_volume() {
    let mut s = fresh(700);
    s.set_retention(0, 1, T0).unwrap();
    // 64 snapshots with the longest names: `Refs` takes more than one block.
    for i in 0..format::MAX_SNAPSHOTS {
        s.snapshot(&format!("{i:064}"), None, T0).unwrap();
    }
    assert!(format::Object::encode(s.refs()).len() > BLOCK_SIZE);
    // Fill the rest in single blocks, aborting every other write, so free space ends up in
    // one-block holes.
    let mut t = T0;
    'fill: loop {
        for keep in [true, false] {
            t += 60;
            let mut tx = s.begin(t).unwrap();
            match tx.write_file(&format!("f{t}"), &data(4000, t as u8)) {
                Ok(()) => {}
                Err(Error::NoSpace) => break 'fill,
                Err(e) => panic!("{e}"),
            }
            if !keep {
                tx.abort();
                continue;
            }
            match tx.commit(&by("fill")) {
                Ok(_) => {}
                Err(Error::NoSpace) => break 'fill,
                Err(e) => panic!("{e}"),
            }
        }
    }
    // Policy changes, snapshot deletes and GC still work.
    s.set_retention(0, 1, t).unwrap();
    s.delete_snapshot(&format!("{:064}", 0), t).unwrap();
    let stats = s.gc(t).unwrap();
    assert!(stats.dropped > 0);
    let free = s.free_blocks();
    let s = reopen(s);
    assert_eq!(s.free_blocks(), free);
}

#[test]
fn writes_and_policy_changes_go_on_when_gc_frees_only_small_holes() {
    let mut s = fresh(1221);
    s.set_retention(0, 0, T0).unwrap();
    // Two empty commits a day until the volume is full; GC keeping one a day then frees every
    // other block, so no run of 16 free blocks is left anywhere.
    let mut i = 0;
    loop {
        let t = T0 + (i / 2) * DAY + (i % 2) * 3600;
        match s.begin(t).unwrap().commit(&by("tick")) {
            Ok(_) => i += 1,
            Err(Error::NoSpace) => break,
            Err(e) => panic!("{e}"),
        }
    }
    let now = T0 + (i / 2 + 1) * DAY;
    let stats = s.gc(now).unwrap();
    assert!(stats.freed_blocks > 300, "{stats:?}");
    // Small writes use the holes; the policy can still change and GC can run again.
    // (Objects of one block only: the holes are single blocks, and v1 never moves live data
    // to merge them, ADR-0007.)
    for k in 0..40 {
        write(&mut s, now + k, &format!("f{k}"), b"small");
    }
    s.set_retention(0, 1, now + 200).unwrap();
    let again = s.gc(now + 200).unwrap();
    assert!(again.dropped > 0);
    let free = s.free_blocks();
    let mut s = reopen(s);
    assert_eq!(s.free_blocks(), free);
    assert_eq!(s.read_file("f39").unwrap(), b"small");
}

#[test]
fn gc_without_room_reports_no_space_and_changes_nothing() {
    let mut s = fresh(2048);
    s.set_retention(0, 1, T0).unwrap();
    // 64 snapshots with the longest names on every other commit: the snapshots alone need a
    // `Refs` of several blocks, and each of their commits a graft once the others go.
    for i in 0..2 * format::MAX_SNAPSHOTS as i64 {
        let id = write(&mut s, T0 + i * 60, "f", &data(100, i as u8));
        if i % 2 == 0 {
            s.snapshot(&format!("{i:064}"), Some(&id), T0 + i * 60)
                .unwrap();
        }
    }
    // Free space only in one-block holes.
    s.fragment(2);
    let (head, refs, free) = (s.head(), s.refs().clone(), s.free_blocks());
    assert_eq!(s.gc(T0 + 10 * DAY), Err(Error::NoSpace));
    assert_eq!((s.head(), s.refs(), s.free_blocks()), (head, &refs, free));
    let s = reopen(s);
    assert_eq!((s.head(), s.refs()), (head, &refs));
}

#[test]
fn a_second_gc_at_the_same_time_keeps_what_the_first_kept() {
    let mut s = fresh(770);
    s.set_retention(0, 0, T0).unwrap();
    let mut i = 0;
    loop {
        let t = T0 + (i / 2) * DAY + (i % 2) * 3600;
        match s.begin(t).unwrap().commit(&by("tick")) {
            Ok(_) => i += 1,
            Err(Error::NoSpace) => break,
            Err(e) => panic!("{e}"),
        }
    }
    let now = T0 + (i / 2 + 1) * DAY;
    let first = s.gc(now).unwrap();
    let second = s.gc(now).unwrap();
    assert_eq!((second.kept, second.dropped), (first.kept, 0));
}
