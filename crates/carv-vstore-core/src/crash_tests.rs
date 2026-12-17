//! P5.3: crash consistency. A workload of transactions runs on a [`CrashDevice`] that loses
//! power after a random number of writes and flushes; every image a reboot could then find must
//! open at exactly the last acknowledged state, or at the state of the commit that was in
//! flight when the power went (format §8). The recovered volume must also accept new commits.

extern crate std;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use std::format;

use proptest::prelude::*;

use crate::crash::CrashDevice;
use crate::format::{SUPERBLOCK_A, SUPERBLOCK_B};
use crate::*;

const T0: i64 = 1_797_379_200;

/// Everything a volume holds: path → (mtime, contents, `None` for a directory).
type Tree = BTreeMap<String, (i64, Option<Vec<u8>>)>;

/// One complete version: the head commit's time (each step commits at its own time, so it
/// names the commit) and the tree.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Version {
    head_time: i64,
    tree: Tree,
}

const FILES: [&str; 6] = ["a", "b", "d/x", "d/y", "e/z", "d/f/w"];
const DIRS: [&str; 3] = ["d", "e", "d/f"];
const SIZES: [usize; 6] = [0, 10, 4096, 5000, 70_000, 140_000];

#[derive(Clone, Debug)]
enum Op {
    Write { file: usize, size: usize, seed: u8 },
    Mkdir(usize),
    Remove(usize),
    Rename(usize, usize),
}

#[derive(Clone, Debug)]
struct Step {
    ops: Vec<Op>,
    commit: bool,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..FILES.len(), 0..SIZES.len(), any::<u8>())
            .prop_map(|(file, size, seed)| Op::Write { file, size, seed }),
        2 => (0..DIRS.len()).prop_map(Op::Mkdir),
        1 => (0..FILES.len() + DIRS.len()).prop_map(Op::Remove),
        1 => (0..FILES.len() + DIRS.len(), 0..FILES.len() + DIRS.len())
            .prop_map(|(a, b)| Op::Rename(a, b)),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    (
        prop::collection::vec(op(), 1..6),
        prop::bool::weighted(0.85),
    )
        .prop_map(|(ops, commit)| Step { ops, commit })
}

fn path(i: usize) -> &'static str {
    if i < FILES.len() {
        FILES[i]
    } else {
        DIRS[i - FILES.len()]
    }
}

fn data(size: usize, seed: u8) -> Vec<u8> {
    let mut x = 0x2545_f491_4f6c_dd1d_u64 ^ u64::from(seed);
    (0..size)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// Sorts an operation's result: a device failure ends the run (the power went), an error the
/// workload can cause by itself (removing a missing file, a full volume) is part of it, and
/// anything else is a store bug.
fn device_ok<T>(r: Result<T>) -> core::result::Result<(), DeviceError> {
    match r {
        Ok(_) => Ok(()),
        Err(Error::Device(e)) => Err(e),
        Err(
            Error::NotFound
            | Error::AlreadyExists
            | Error::NotADirectory
            | Error::IsADirectory
            | Error::NotEmpty
            | Error::InvalidRename
            | Error::NoSpace,
        ) => Ok(()),
        Err(e) => panic!("store error during the workload: {e}"),
    }
}

fn apply<D: BlockDevice>(
    tx: &mut Transaction<'_, D>,
    op: &Op,
) -> core::result::Result<(), DeviceError> {
    match op {
        Op::Write { file, size, seed } => {
            device_ok(tx.write_file(FILES[*file], &data(SIZES[*size], *seed)))
        }
        Op::Mkdir(d) => device_ok(tx.mkdir(DIRS[*d])),
        Op::Remove(p) => device_ok(tx.remove(path(*p))),
        Op::Rename(a, b) => device_ok(tx.rename(path(*a), path(*b))),
    }
}

fn dump_tx<D: BlockDevice>(tx: &mut Transaction<'_, D>) -> Result<Tree> {
    let mut out = Tree::new();
    let mut dirs = Vec::from([String::new()]);
    while let Some(dir) = dirs.pop() {
        for e in tx.list(&dir)? {
            let p = join(&dir, &e.name);
            if e.meta.kind == EntryKind::Dir {
                out.insert(p.clone(), (e.meta.mtime, None));
                dirs.push(p);
            } else {
                let bytes = tx.read_file(&p)?;
                out.insert(p, (e.meta.mtime, Some(bytes)));
            }
        }
    }
    Ok(out)
}

fn dump(store: &mut Store<RamDevice>) -> Result<Version> {
    let mut tree = Tree::new();
    let mut dirs = Vec::from([String::new()]);
    while let Some(dir) = dirs.pop() {
        for e in store.list(&dir)? {
            let p = join(&dir, &e.name);
            if e.meta.kind == EntryKind::Dir {
                tree.insert(p.clone(), (e.meta.mtime, None));
                dirs.push(p);
            } else {
                let bytes = store.read_file(&p)?;
                tree.insert(p, (e.meta.mtime, Some(bytes)));
            }
        }
    }
    Ok(Version {
        head_time: store.head_commit().time,
        tree,
    })
}

/// The tree a commit's `root` points at, read straight from the objects (any commit, not only
/// the head).
fn dump_root(store: &mut Store<RamDevice>, root: &Pointer) -> Result<Tree> {
    let mut out = Tree::new();
    let mut dirs = Vec::from([(String::new(), *root)]);
    while let Some((dir, ptr)) = dirs.pop() {
        let t: format::Tree = store.read_object(&ptr)?;
        for e in t.entries {
            let p = join(&dir, &e.name);
            if e.kind == EntryKind::Dir {
                out.insert(p.clone(), (e.mtime, None));
                dirs.push((p, e.pointer));
            } else {
                let bytes = store.read_file_entry(&e)?;
                out.insert(p, (e.mtime, Some(bytes)));
            }
        }
    }
    Ok(out)
}

/// Every version the commit chain holds, newest first, with each commit's files read back
/// (which verifies their blobs, also those only older commits still reach).
fn history(store: &mut Store<RamDevice>) -> Result<Vec<Version>> {
    let mut out = Vec::new();
    let mut commit = store.head_commit().clone();
    loop {
        out.push(Version {
            head_time: commit.time,
            tree: dump_root(store, &commit.root)?,
        });
        let Some(parent) = commit.parent else {
            return Ok(out);
        };
        commit = store.read_object(&parent)?;
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        String::from(name)
    } else {
        format!("{dir}/{name}")
    }
}

/// Stops the run on an injected device failure; any other error is a store bug.
fn or_crash<T>(r: Result<T>) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(Error::Device(_)) => None,
        Err(e) => panic!("store error during the workload: {e}"),
    }
}

/// What a run leaves behind: the crashed device and the versions a reboot may find (the last
/// acknowledged one first).
struct Run {
    dev: CrashDevice,
    allowed: Vec<Version>,
    /// Every acknowledged version, oldest (the empty volume `mkfs` made) first.
    history: Vec<Version>,
    commits: usize,
    /// Whether the allocator wrapped around and reused freed blocks.
    wrapped: bool,
    /// Writes and flushes the workload itself issued (after `mkfs`, before the final flush),
    /// the range a crash point is drawn from.
    workload_ops: u64,
}

/// Leave this much room, so the workload never fills the volume and the check after recovery
/// can still commit.
const RESERVE: u64 = 48;

/// Formats a volume, then runs `steps` with the power failing after `crash_after` writes and
/// flushes (never, for `None`).
fn run(steps: &[Step], crash_after: Option<u64>, seed: u64) -> Run {
    // A small volume, so that the allocator wraps and reuses blocks within a run.
    let mut store = Store::mkfs(
        CrashDevice::with_seed(RamDevice::new(512), seed),
        MkfsOptions {
            volume_id: [1; 16],
            time: T0,
        },
    )
    .unwrap();
    let start = store.dev.ops();
    if let Some(n) = crash_after {
        store.dev.crash_after(n);
    }
    let mut acked = Version {
        head_time: T0,
        tree: Tree::new(),
    };
    let mut history = Vec::from([acked.clone()]);
    let mut in_flight = None;
    let mut commits = 0;
    let mut wrapped = false;
    let mut cursor = store.cursor();
    'steps: for (i, s) in steps.iter().enumerate() {
        if store.free_blocks() < RESERVE {
            break;
        }
        let time = T0 + 1 + i as i64;
        let Some(mut tx) = or_crash(store.begin(time)) else {
            break;
        };
        for op in &s.ops {
            if apply(&mut tx, op).is_err() {
                break 'steps;
            }
        }
        if !s.commit {
            tx.abort();
        } else {
            let Some(tree) = or_crash(dump_tx(&mut tx)) else {
                break;
            };
            match tx.commit(&CommitMeta::default()) {
                Ok(_) => {
                    acked = Version {
                        head_time: time,
                        tree,
                    };
                    history.push(acked.clone());
                    commits += 1;
                }
                Err(Error::Device(_)) => {
                    // The commit is only possible on disk if its superblock was issued.
                    let dev = &store.dev;
                    if dev.unflushed_write_to(SUPERBLOCK_A) || dev.unflushed_write_to(SUPERBLOCK_B)
                    {
                        in_flight = Some(Version {
                            head_time: time,
                            tree,
                        });
                    }
                    break;
                }
                // A full volume refuses the commit and keeps the last version.
                Err(Error::NoSpace) => {}
                Err(e) => panic!("commit failed: {e}"),
            }
        }
        if store.dev.crashed() {
            break;
        }
        wrapped |= store.cursor() < cursor;
        cursor = store.cursor();
    }
    let mut allowed = Vec::from([acked]);
    allowed.extend(in_flight);
    let workload_ops = store.dev.ops() - start;
    Run {
        dev: store.into_device(),
        allowed,
        history,
        commits,
        wrapped,
        workload_ops,
    }
}

/// Reboots from the image `seed` picks, checks that it holds one complete allowed version and
/// that the volume still takes commits; returns which version it found.
fn check_recovery(run: &Run, seed: u64) -> core::result::Result<usize, TestCaseError> {
    let image = run.dev.crash_image(seed);
    let mut store = match Store::open(image) {
        Ok(s) => s,
        Err(e) => return Err(TestCaseError::fail(format!("open failed: {e}"))),
    };
    // A newer superblock is only ever written once its objects are durable, so a crash never
    // needs the fallback for damaged objects.
    prop_assert!(!store.degraded(), "open fell back to the older superblock");
    let found = dump(&mut store).map_err(|e| TestCaseError::fail(format!("read: {e}")))?;
    let Some(which) = run.allowed.iter().position(|v| *v == found) else {
        return Err(TestCaseError::fail(format!(
            "recovered head {} with {:?}; allowed heads {:?}",
            found.head_time,
            found.tree.keys().collect::<Vec<_>>(),
            run.allowed.iter().map(|v| v.head_time).collect::<Vec<_>>()
        )));
    };
    // No commit got lost from the history either: walking the parents gives every
    // acknowledged version (after the in-flight one, if that is what the reboot found), and
    // reading each one's files verifies the blobs only older commits reach.
    let mut expect_history: Vec<Version> = run.history.iter().rev().cloned().collect();
    if which == 1 {
        expect_history.insert(0, found.clone());
    }
    let got = history(&mut store).map_err(|e| TestCaseError::fail(format!("history: {e}")))?;
    prop_assert!(
        got == expect_history,
        "history {:?}; expected {:?}",
        got.iter().map(|v| v.head_time).collect::<Vec<_>>(),
        expect_history
            .iter()
            .map(|v| v.head_time)
            .collect::<Vec<_>>()
    );
    // The recovered volume is a normal one: change it, reopen, and see the change.
    let mut tx = store.begin(T0 + 1000).unwrap();
    tx.write_file("after-crash", b"ok").unwrap();
    tx.commit(&CommitMeta::default()).unwrap();
    let mut store = Store::open(store.into_device()).unwrap();
    let mut expect = found;
    expect.head_time = T0 + 1000;
    expect.tree.insert(
        String::from("after-crash"),
        (T0 + 1000, Some(Vec::from(&b"ok"[..]))),
    );
    prop_assert_eq!(dump(&mut store).unwrap(), expect);
    Ok(which)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    /// P5.3's acceptance property.
    #[test]
    fn open_after_any_crash_gives_the_last_committed_state(
        steps in prop::collection::vec(step(), 1..16),
        crash_at in 0u32..=1000,
        flush_seed in any::<u64>(),
        seeds in prop::array::uniform3(any::<u64>()),
    ) {
        // Pick the crash point within the workload's own length.
        let total = run(&steps, None, flush_seed).workload_ops;
        let run = run(&steps, Some(total * u64::from(crash_at) / 1000), flush_seed);
        for seed in seeds {
            check_recovery(&run, seed)?;
        }
    }
}

/// A fixed workload, crashed at every single write and flush in turn.
#[test]
fn crash_at_every_point_of_a_fixed_workload() {
    let steps = [
        Step {
            ops: Vec::from([
                Op::Mkdir(0),
                Op::Write {
                    file: 2,
                    size: 4,
                    seed: 1,
                },
                Op::Write {
                    file: 0,
                    size: 1,
                    seed: 2,
                },
            ]),
            commit: true,
        },
        Step {
            ops: Vec::from([Op::Write {
                file: 1,
                size: 5,
                seed: 3,
            }]),
            commit: false,
        },
        Step {
            ops: Vec::from([
                Op::Write {
                    file: 2,
                    size: 3,
                    seed: 4,
                },
                Op::Rename(0, 1),
                Op::Mkdir(1),
            ]),
            commit: true,
        },
        Step {
            ops: Vec::from([
                Op::Remove(1),
                Op::Write {
                    file: 4,
                    size: 5,
                    seed: 5,
                },
            ]),
            commit: true,
        },
    ];
    let full = run(&steps, None, 0);
    assert_eq!(full.commits, 3);
    let total = full.workload_ops;
    assert!(total > 20, "{total} operations");
    let mut saw_in_flight = false;
    for k in 0..=total {
        let r = run(&steps, Some(k), k);
        for seed in 0..6 {
            saw_in_flight |= check_recovery(&r, seed).unwrap() == 1;
        }
    }
    assert!(
        saw_in_flight,
        "no reboot found the commit that was in flight"
    );
}

#[test]
fn crash_image_keeps_flushed_writes_and_may_drop_the_rest() {
    let mut dev = CrashDevice::new(RamDevice::new(4));
    dev.write(1, &[1; 4096]).unwrap();
    dev.flush().unwrap();
    dev.write(2, &[2; 4096]).unwrap();
    let mut buf = [0; 4096];
    dev.read(2, &mut buf).unwrap();
    assert_eq!(buf, [2; 4096], "reads see unflushed writes");
    dev.crash_after(0);
    assert_eq!(dev.write(3, &[3; 4096]), Err(DeviceError::Io));
    assert!(dev.crashed());
    assert_eq!(dev.read(1, &mut buf), Err(DeviceError::Io));
    let mut outcomes = [false; 3]; // block 2: old, new, torn
    for seed in 0..64 {
        let img = dev.crash_image(seed);
        let b = img.as_bytes();
        assert!(b[4096..8192].iter().all(|&x| x == 1));
        assert!(
            b[3 * 4096..].iter().all(|&x| x == 0),
            "the failed write never lands"
        );
        let blk = &b[8192..12288];
        if blk.iter().all(|&x| x == 0) {
            outcomes[0] = true;
        } else if blk.iter().all(|&x| x == 2) {
            outcomes[1] = true;
        } else {
            outcomes[2] = true;
        }
    }
    assert_eq!(outcomes, [true; 3]);
}

/// An aborted transaction's blocks must not be reused before a flush: the device may still
/// apply its writes after the new ones (format §8).
#[test]
fn aborted_writes_cannot_overwrite_reused_blocks() {
    for seed in 0..16 {
        let mut store = Store::mkfs(
            CrashDevice::with_seed(RamDevice::new(512), seed),
            MkfsOptions::default(),
        )
        .unwrap();
        // Fill most of the volume (all but the GC reserve and some slack), then give it back.
        let big = data((store.free_blocks() as usize - 40) * BLOCK_SIZE, 1);
        let mut tx = store.begin(T0).unwrap();
        tx.write_file("big", &big).unwrap();
        tx.abort();
        // 30 blocks no longer fit after the cursor: the allocator wraps into big's blocks.
        let x = data(30 * BLOCK_SIZE - 7, 2);
        let mut tx = store.begin(T0 + 1).unwrap();
        tx.write_file("x", &x).unwrap();
        tx.commit(&CommitMeta::default()).unwrap();
        let image = store.into_device().crash_image(seed);
        let mut store = Store::open(image).unwrap();
        assert_eq!(store.read_file("x").unwrap(), x, "seed {seed}");
    }
}

/// Power loss while the allocator is reusing blocks it got back from aborted writes.
#[test]
fn crash_while_reusing_freed_blocks() {
    let w = |file, size, seed| Op::Write { file, size, seed };
    let mut steps = Vec::from([Step {
        ops: Vec::from([w(0, 4, 1)]),
        commit: true,
    }]);
    // Aborted big writes move the cursor around the volume and give their blocks back.
    for i in 0..5 {
        steps.push(Step {
            ops: Vec::from([w(0, 5, 10 + i), w(1, 5, 20 + i), w(0, 5, 30 + i)]),
            commit: false,
        });
    }
    steps.push(Step {
        ops: Vec::from([w(1, 5, 2), w(0, 3, 3)]),
        commit: true,
    });
    steps.push(Step {
        ops: Vec::from([Op::Rename(1, 0), w(1, 2, 4)]),
        commit: true,
    });
    let full = run(&steps, None, 7);
    assert!(full.wrapped, "the workload must make the allocator wrap");
    assert_eq!(full.commits, 3);
    let total = full.workload_ops;
    let mut found = [false; 2];
    for k in 0..=total {
        let r = run(&steps, Some(k), k ^ 0x5a5a);
        for seed in 0..2 {
            found[check_recovery(&r, 2 * k + seed).unwrap()] = true;
        }
    }
    assert_eq!(found, [true, true]);
}
