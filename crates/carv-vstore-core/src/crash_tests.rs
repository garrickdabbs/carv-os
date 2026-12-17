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
use crate::*;

const T0: i64 = 1_797_379_200;

/// Everything a volume holds: path → contents (`None` for a directory).
type Snapshot = BTreeMap<String, Option<Vec<u8>>>;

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

/// Runs `f` and turns a device failure into `Err`, anything else into `Ok` (an operation that
/// fails for its own reasons, like removing a missing file, is part of the workload).
fn device_ok<T>(r: Result<T>) -> core::result::Result<(), DeviceError> {
    match r {
        Err(Error::Device(e)) => Err(e),
        _ => Ok(()),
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

fn dump_tx<D: BlockDevice>(tx: &mut Transaction<'_, D>) -> Result<Snapshot> {
    let mut out = Snapshot::new();
    let mut dirs = Vec::from([String::new()]);
    while let Some(dir) = dirs.pop() {
        for e in tx.list(&dir)? {
            let p = if dir.is_empty() {
                e.name.clone()
            } else {
                format!("{dir}/{}", e.name)
            };
            if e.meta.kind == EntryKind::Dir {
                out.insert(p.clone(), None);
                dirs.push(p);
            } else {
                let bytes = tx.read_file(&p)?;
                out.insert(p, Some(bytes));
            }
        }
    }
    Ok(out)
}

fn dump(store: &mut Store<RamDevice>) -> Result<Snapshot> {
    let mut out = Snapshot::new();
    let mut dirs = Vec::from([String::new()]);
    while let Some(dir) = dirs.pop() {
        for e in store.list(&dir)? {
            let p = if dir.is_empty() {
                e.name.clone()
            } else {
                format!("{dir}/{}", e.name)
            };
            if e.meta.kind == EntryKind::Dir {
                out.insert(p.clone(), None);
                dirs.push(p);
            } else {
                let bytes = store.read_file(&p)?;
                out.insert(p, Some(bytes));
            }
        }
    }
    Ok(out)
}

/// What a run leaves behind: the crashed device and the states a reboot may find.
struct Run {
    dev: CrashDevice,
    allowed: Vec<Snapshot>,
    commits: usize,
}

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
    if let Some(n) = crash_after {
        store.dev.crash_after(n);
    }
    let mut acked = Snapshot::new();
    let mut in_flight = None;
    let mut commits = 0;
    'steps: for (i, s) in steps.iter().enumerate() {
        let Ok(mut tx) = store.begin(T0 + 1 + i as i64) else {
            break;
        };
        for op in &s.ops {
            if apply(&mut tx, op).is_err() {
                break 'steps;
            }
        }
        if !s.commit {
            tx.abort();
            if store.dev.crashed() {
                break;
            }
            continue;
        }
        let Ok(candidate) = dump_tx(&mut tx) else {
            break;
        };
        match tx.commit(&CommitMeta::default()) {
            Ok(_) => {
                acked = candidate;
                commits += 1;
            }
            Err(Error::Device(_)) => {
                in_flight = Some(candidate);
                break;
            }
            // A full volume refuses the commit and keeps the last state.
            Err(Error::NoSpace) => {}
            Err(e) => panic!("commit failed: {e}"),
        }
    }
    let mut allowed = Vec::from([acked]);
    allowed.extend(in_flight);
    Run {
        dev: store.into_device(),
        allowed,
        commits,
    }
}

/// Reboots from the image `seed` picks and checks the recovered state and that the volume
/// still takes commits.
fn check_recovery(run: &Run, seed: u64) -> core::result::Result<(), TestCaseError> {
    let image = run.dev.crash_image(seed);
    let mut store = match Store::open(image) {
        Ok(s) => s,
        Err(e) => return Err(TestCaseError::fail(format!("open failed: {e}"))),
    };
    // A newer superblock is only ever written once its objects are durable, so a crash never
    // needs the fallback for damaged objects.
    prop_assert!(!store.degraded(), "open fell back to the older superblock");
    let state = dump(&mut store).map_err(|e| TestCaseError::fail(format!("read: {e}")))?;
    prop_assert!(
        run.allowed.contains(&state),
        "recovered {:?}, allowed {:?}",
        state.keys().collect::<Vec<_>>(),
        run.allowed
            .iter()
            .map(|s| s.keys().collect::<Vec<_>>())
            .collect::<Vec<_>>()
    );
    // The recovered volume is a normal one: change it, reopen, and see the change.
    let mut tx = store.begin(T0 + 1000).unwrap();
    tx.write_file("after-crash", b"ok").unwrap();
    tx.commit(&CommitMeta::default()).unwrap();
    let mut store = Store::open(store.into_device()).unwrap();
    prop_assert_eq!(store.read_file("after-crash").unwrap(), b"ok");
    let mut expect = state;
    expect.insert(String::from("after-crash"), Some(Vec::from(&b"ok"[..])));
    prop_assert_eq!(dump(&mut store).unwrap(), expect);
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    /// P5.3's acceptance property.
    #[test]
    fn open_after_any_crash_gives_the_last_committed_state(
        steps in prop::collection::vec(step(), 1..8),
        crash_after in 0u64..400,
        flush_seed in any::<u64>(),
        seeds in prop::array::uniform3(any::<u64>()),
    ) {
        let run = run(&steps, Some(crash_after), flush_seed);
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
    let total = full.dev.ops();
    assert!(total > 20, "{total} operations");
    let mut saw_in_flight = false;
    for k in 0..=total {
        let r = run(&steps, Some(k), k);
        saw_in_flight |= r.allowed.len() == 2;
        for seed in 0..6 {
            check_recovery(&r, seed).unwrap();
        }
    }
    assert!(saw_in_flight);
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
        // Fill most of the volume, then give it all back.
        let big = data((store.free_blocks() as usize - 24) * BLOCK_SIZE, 1);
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
