//! Host tests: the format's test vectors, mkfs/open, path operations, deduplication and the
//! superblock fallback.

extern crate std;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use std::format;

use crate::format::{
    self, CHUNK_SIZE, ChunkList, Commit, Entry, Object, Refs, SUPERBLOCK_A, SUPERBLOCK_B,
    Superblock, Tree, blob_id,
};
use crate::*;

const T0: i64 = 1_797_379_200; // 2026-12-16 00:00:00 UTC

fn hex(id: &Id) -> String {
    format!("{id}")
}

fn fresh(blocks: u64) -> Store<RamDevice> {
    Store::mkfs(
        RamDevice::new(blocks),
        MkfsOptions {
            volume_id: [7; 16],
            time: T0,
        },
    )
    .unwrap()
}

fn meta(msg: &str) -> CommitMeta {
    CommitMeta {
        principal: 1000,
        program: [0xab; 32],
        budget: 3,
        message: String::from(msg),
    }
}

fn reopen(store: Store<RamDevice>) -> Store<RamDevice> {
    Store::open(store.into_device()).unwrap()
}

/// Pseudo-random bytes (xorshift64), so no two chunks are alike.
fn pattern(len: usize, seed: u8) -> Vec<u8> {
    let mut x = 0x9e37_79b9_7f4a_7c15_u64 ^ u64::from(seed);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn names(list: &[DirEntry]) -> Vec<&str> {
    list.iter().map(|e| e.name.as_str()).collect()
}

#[test]
fn spec_test_vectors() {
    assert_eq!(
        hex(&blob_id(b"")),
        "7784b17d1d8ff658cfe8f0e111316a964c95233a486ccbdfaf86539c9e3e3a30"
    );
    let hello = blob_id(b"hello\n");
    assert_eq!(
        hex(&hello),
        "682d6bab9123b878735db0e1c02d73997f75609adbd8349d6b62815cd3c2acc7"
    );
    assert_eq!(
        hex(&Tree::default().id()),
        "f6d73ac1efa2c4d89e0a2a3869850671f018be52c2ce2414403a00e486ae54c4"
    );
    // The block number does not change the ID (format §5).
    for block in [0, 300, 9999] {
        let tree = Tree {
            entries: vec![Entry {
                name: String::from("hello.txt"),
                kind: EntryKind::File,
                mtime: T0,
                size: 6,
                pointer: Pointer {
                    id: hello,
                    block,
                    len: 6,
                    kind: Kind::Blob,
                },
            }],
        };
        assert_eq!(
            hex(&tree.id()),
            "7164c1617dd04a45f175141f942c4d97af45eb23202fcac692af970680b054ad"
        );
        assert_eq!(Tree::decode(&tree.encode()).unwrap(), tree);
    }
}

#[test]
fn decoders_refuse_non_canonical_objects() {
    let p = |name: &str| Entry {
        name: String::from(name),
        kind: EntryKind::File,
        mtime: 0,
        size: 0,
        pointer: Pointer {
            id: blob_id(b""),
            block: 0,
            len: 0,
            kind: Kind::Blob,
        },
    };
    let unsorted = Tree {
        entries: vec![p("b"), p("a")],
    };
    assert!(matches!(
        Tree::decode(&unsorted.encode()),
        Err(Error::Corrupt(_))
    ));
    let dup = Tree {
        entries: vec![p("a"), p("a")],
    };
    assert!(Tree::decode(&dup.encode()).is_err());
    let mut trailing = Tree {
        entries: vec![p("a")],
    }
    .encode();
    trailing.push(0);
    assert!(Tree::decode(&trailing).is_err());
    let bad_name = Tree {
        entries: vec![p("..")],
    };
    assert!(Tree::decode(&bad_name.encode()).is_err());
    // A file whose size does not match its pointer.
    let mut wrong = p("a");
    wrong.size = 5;
    assert!(
        Tree::decode(
            &Tree {
                entries: vec![wrong]
            }
            .encode()
        )
        .is_err()
    );
    // Truncation anywhere is an error, never a panic.
    let good = Tree {
        entries: vec![p("a"), p("b")],
    }
    .encode();
    for cut in 0..good.len() {
        assert!(Tree::decode(&good[..cut]).is_err());
    }
    let refs = Refs::default().encode();
    assert_eq!(Refs::decode(&refs).unwrap(), Refs::default());
    for cut in 0..refs.len() {
        assert!(Refs::decode(&refs[..cut]).is_err());
    }
}

#[test]
fn mkfs_writes_slot_b_and_opens_empty() {
    let store = fresh(1024);
    let sb = store.superblock().clone();
    assert_eq!(sb.sequence, 1);
    assert_eq!(sb.slot(), SUPERBLOCK_B);
    assert_eq!(sb.total_blocks, 1024);
    assert_eq!(store.head_commit().message, "mkfs");
    assert_eq!(store.head_commit().parent, None);
    assert_eq!(store.refs(), &Refs::default());
    // Empty tree, refs and commit: three blocks, plus the two superblocks.
    assert_eq!(store.head_commit().new_bytes, 3 * 4096);
    assert_eq!(store.used_blocks(), 5);

    let dev = store.into_device();
    assert!(dev.as_bytes()[..4096].iter().all(|&b| b == 0));
    let mut store = Store::open(dev).unwrap();
    assert!(!store.degraded());
    assert_eq!(store.superblock(), &sb);
    assert_eq!(store.used_blocks(), 5);
    assert!(store.list("/").unwrap().is_empty());
    assert_eq!(store.stat("").unwrap().kind, EntryKind::Dir);
}

#[test]
fn open_refuses_blank_and_tiny_devices() {
    assert_eq!(
        Store::open(RamDevice::new(1024)).err(),
        Some(Error::NotAVolume)
    );
    assert_eq!(
        Store::mkfs(RamDevice::new(511), MkfsOptions::default()).err(),
        Some(Error::DeviceTooSmall)
    );
}

#[test]
fn create_read_rename_delete() {
    let mut store = fresh(2048);
    let mut tx = store.begin(T0 + 10).unwrap();
    tx.mkdir("/home").unwrap();
    tx.mkdir("/home/ada").unwrap();
    tx.write_file("/home/ada/notes.txt", b"first").unwrap();
    tx.write_file("/home/ada/empty", b"").unwrap();
    assert_eq!(tx.read_file("/home/ada/notes.txt").unwrap(), b"first");
    let c1 = tx.commit(&meta("create")).unwrap();

    let mut store = reopen(store);
    assert_eq!(store.head(), c1);
    let head = store.head_commit().clone();
    assert_eq!(head.principal, 1000);
    assert_eq!(head.program, [0xab; 32]);
    assert_eq!(head.budget, 3);
    assert_eq!(head.message, "create");
    assert_eq!(head.time, T0 + 10);
    assert_eq!(store.read_file("home/ada/notes.txt").unwrap(), b"first");
    assert_eq!(store.read_file("/home/ada/empty").unwrap(), b"");
    assert_eq!(
        names(&store.list("/home/ada").unwrap()),
        ["empty", "notes.txt"]
    );
    let st = store.stat("/home/ada/notes.txt").unwrap();
    assert_eq!((st.kind, st.size, st.mtime), (EntryKind::File, 5, T0 + 10));

    let mut tx = store.begin(T0 + 20).unwrap();
    tx.rename("/home/ada/notes.txt", "/home/ada/todo.txt")
        .unwrap();
    tx.rename("/home/ada", "/home/lovelace").unwrap();
    tx.write_file("/home/lovelace/todo.txt", b"second").unwrap();
    tx.commit(&meta("rename")).unwrap();

    let mut store = reopen(store);
    assert_eq!(store.read_file("/home/ada/notes.txt"), Err(Error::NotFound));
    assert_eq!(
        store.read_file("/home/lovelace/todo.txt").unwrap(),
        b"second"
    );
    assert_eq!(names(&store.list("/home").unwrap()), ["lovelace"]);
    assert_eq!(store.stat("/home").unwrap().mtime, T0 + 20);

    let mut tx = store.begin(T0 + 30).unwrap();
    assert_eq!(tx.remove("/home/lovelace"), Err(Error::NotEmpty));
    tx.remove("/home/lovelace/todo.txt").unwrap();
    tx.remove("/home/lovelace/empty").unwrap();
    tx.remove("/home/lovelace").unwrap();
    tx.commit(&meta("delete")).unwrap();

    let mut store = reopen(store);
    assert!(store.list("/home").unwrap().is_empty());
    // History keeps every version: the parent chain leads back to mkfs.
    let mut n = 1;
    let mut c = store.head_commit().clone();
    while let Some(p) = c.parent {
        c = store.read_object::<Commit>(&p).unwrap();
        n += 1;
    }
    assert_eq!(n, 4);
    assert_eq!(c.message, "mkfs");
}

#[test]
fn large_files_are_chunked() {
    let mut store = fresh(2048);
    let sizes = [
        CHUNK_SIZE - 1,
        CHUNK_SIZE,
        CHUNK_SIZE + 1,
        3 * CHUNK_SIZE + 123,
    ];
    let mut tx = store.begin(T0).unwrap();
    for (i, &len) in sizes.iter().enumerate() {
        tx.write_file(&format!("f{i}"), &pattern(len, i as u8))
            .unwrap();
    }
    tx.commit(&meta("big")).unwrap();
    let mut store = reopen(store);
    for (i, &len) in sizes.iter().enumerate() {
        let path = format!("f{i}");
        assert_eq!(store.read_file(&path).unwrap(), pattern(len, i as u8));
        let e = store.entry(&path).unwrap().unwrap();
        let expect = if len > CHUNK_SIZE {
            Kind::ChunkList
        } else {
            Kind::Blob
        };
        assert_eq!(e.pointer.kind, expect);
    }
    let e = store.entry("f3").unwrap().unwrap();
    let list: ChunkList = store.read_object(&e.pointer).unwrap();
    assert_eq!(list.chunks.len(), 4);
}

#[test]
fn identical_blobs_are_stored_once() {
    let mut store = fresh(2048);
    let data = pattern(3 * CHUNK_SIZE, 9);
    let mut tx = store.begin(T0).unwrap();
    tx.write_file("a", &data).unwrap();
    tx.commit(&meta("a")).unwrap();
    let first = store.head_commit().new_bytes;
    let used = store.used_blocks();

    // Same data again, after a reopen (the index is rebuilt from disk).
    let mut store = reopen(store);
    let mut tx = store.begin(T0 + 1).unwrap();
    tx.write_file("b", &data).unwrap();
    tx.commit(&meta("b")).unwrap();
    // Only the new root tree and the commit: one block each.
    assert_eq!(store.head_commit().new_bytes, 2 * 4096);
    assert_eq!(store.used_blocks(), used + 2);
    assert!(first > 3 * CHUNK_SIZE as u64);
    let ea = store.entry("a").unwrap().unwrap();
    let eb = store.entry("b").unwrap().unwrap();
    assert_eq!(ea.pointer, eb.pointer);

    // Chunks shared between different files are stored once too.
    let mut longer = data.clone();
    longer.extend_from_slice(b"tail");
    let mut tx = store.begin(T0 + 2).unwrap();
    tx.write_file("c", &longer).unwrap();
    tx.commit(&meta("c")).unwrap();
    // A 4-byte tail blob, a chunk list, a root tree and a commit.
    assert_eq!(store.head_commit().new_bytes, 4 * 4096);

    // Repeated chunks inside one file are stored once as well.
    let chunk = pattern(CHUNK_SIZE, 1);
    let twice = [chunk.as_slice(), chunk.as_slice()].concat();
    let mut tx = store.begin(T0 + 3).unwrap();
    tx.write_file("d", &twice).unwrap();
    tx.commit(&meta("d")).unwrap();
    // One 16-block chunk, a chunk list, a root tree and a commit.
    assert_eq!(store.head_commit().new_bytes, 19 * 4096);
    assert_eq!(store.read_file("d").unwrap(), twice);
}

#[test]
fn objects_written_then_dropped_in_one_transaction_are_freed() {
    let mut store = fresh(2048);
    let base = store.used_blocks();
    let mut tx = store.begin(T0).unwrap();
    tx.write_file("x", &pattern(5000, 1)).unwrap();
    tx.write_file("x", &pattern(5000, 2)).unwrap();
    tx.write_file("y", &pattern(9000, 3)).unwrap();
    tx.remove("y").unwrap();
    tx.commit(&meta("x")).unwrap();
    // Only the final x (2 blocks), the root tree and the commit survive.
    assert_eq!(store.used_blocks(), base + 4);
    assert_eq!(store.head_commit().new_bytes, 4 * 4096);
    let used = store.used_blocks();
    let store = reopen(store);
    assert_eq!(store.used_blocks(), used);
}

#[test]
fn abort_leaves_head_and_space_unchanged() {
    let mut store = fresh(1024);
    let head = store.head();
    let used = store.used_blocks();
    let mut tx = store.begin(T0).unwrap();
    tx.mkdir("d").unwrap();
    tx.write_file("d/f", &pattern(20_000, 4)).unwrap();
    assert_eq!(tx.list("d").unwrap().len(), 1);
    tx.abort();
    assert_eq!(store.head(), head);
    assert_eq!(store.used_blocks(), used);
    assert_eq!(store.stat("d"), Err(Error::NotFound));
    {
        let mut tx = store.begin(T0).unwrap();
        tx.write_file("e", b"dropped").unwrap();
    }
    assert_eq!(store.used_blocks(), used);
}

#[test]
fn path_errors() {
    let mut store = fresh(1024);
    let mut tx = store.begin(T0).unwrap();
    tx.mkdir("d").unwrap();
    tx.mkdir("d/e").unwrap();
    tx.write_file("f", b"x").unwrap();
    assert_eq!(tx.mkdir("d"), Err(Error::AlreadyExists));
    assert_eq!(tx.write_file("d", b"x"), Err(Error::IsADirectory));
    assert_eq!(tx.write_file("nope/f", b"x"), Err(Error::NotFound));
    assert_eq!(tx.write_file("f/g", b"x"), Err(Error::NotADirectory));
    assert_eq!(tx.read_file("d"), Err(Error::IsADirectory));
    assert_eq!(tx.list("f"), Err(Error::NotADirectory));
    assert_eq!(tx.write_file("../f", b"x"), Err(Error::InvalidName));
    assert_eq!(tx.write_file("a//b", b"x"), Err(Error::InvalidName));
    assert_eq!(tx.write_file("a/./b", b"x"), Err(Error::InvalidName));
    assert_eq!(tx.write_file("d/", b"x"), Err(Error::InvalidName));
    let long = "n".repeat(256);
    assert_eq!(tx.mkdir(&long), Err(Error::InvalidName));
    let deep = vec!["d"; 65].join("/");
    assert_eq!(tx.stat(&deep), Err(Error::PathTooDeep));
    assert_eq!(tx.remove("/"), Err(Error::InvalidRename));
    assert_eq!(tx.remove("missing"), Err(Error::NotFound));
    assert_eq!(tx.rename("d", "d/e/inside"), Err(Error::InvalidRename));
    assert_eq!(tx.rename("f", "d"), Err(Error::AlreadyExists));
    assert_eq!(tx.rename("d", "f"), Err(Error::AlreadyExists));
    tx.write_file("g", b"g").unwrap();
    tx.rename("g", "f").unwrap();
    assert_eq!(tx.read_file("f").unwrap(), b"g");
    tx.rename("f", "f").unwrap();
    tx.rename("f", "d/e/f").unwrap();
    assert_eq!(names(&tx.list("/").unwrap()), ["d"]);
    tx.commit(&meta("ok")).unwrap();
    assert_eq!(store.read_file("d/e/f").unwrap(), b"g");
}

#[test]
fn directory_full() {
    let mut store = fresh(1024);
    let mut tx = store.begin(T0).unwrap();
    let name = |i: usize| format!("{i:0>200}");
    let mut n = 0;
    loop {
        match tx.write_file(&name(n), b"") {
            Ok(()) => n += 1,
            Err(e) => {
                assert_eq!(e, Error::DirectoryFull);
                break;
            }
        }
    }
    // 4 + n * (68 + 200) <= 65536
    assert_eq!(n, (65_536 - 4) / 268);
    tx.commit(&meta("full")).unwrap();
    assert_eq!(store.list("/").unwrap().len(), n);
}

#[test]
fn superblocks_alternate_and_open_takes_the_newest() {
    let mut store = fresh(1024);
    for i in 0..3 {
        let mut tx = store.begin(T0 + i).unwrap();
        tx.write_file("v", format!("{i}").as_bytes()).unwrap();
        tx.commit(&meta("v")).unwrap();
        assert_eq!(store.superblock().sequence, 2 + i as u64);
    }
    // Sequence 4 is in slot A, 3 in slot B.
    assert_eq!(store.superblock().slot(), SUPERBLOCK_A);
    let mut store = reopen(store);
    assert_eq!(store.read_file("v").unwrap(), b"2");

    // A torn newest superblock: open falls back to the previous commit.
    let mut dev = store.into_device();
    dev.as_bytes_mut()[100] ^= 1;
    let mut store = Store::open(dev).unwrap();
    assert_eq!(store.superblock().sequence, 3);
    assert_eq!(store.read_file("v").unwrap(), b"1");
    assert!(!store.degraded());

    // The next commit overwrites the damaged slot.
    let mut tx = store.begin(T0 + 9).unwrap();
    tx.write_file("v", b"again").unwrap();
    tx.commit(&meta("v")).unwrap();
    assert_eq!(store.superblock().sequence, 4);
    let mut store = reopen(store);
    assert_eq!(store.read_file("v").unwrap(), b"again");
}

#[test]
fn bad_head_falls_back_and_reports_degraded() {
    let mut store = fresh(1024);
    let mut tx = store.begin(T0).unwrap();
    tx.write_file("v", b"one").unwrap();
    tx.commit(&meta("one")).unwrap();
    let mut tx = store.begin(T0 + 1).unwrap();
    tx.write_file("v", b"two").unwrap();
    tx.commit(&meta("two")).unwrap();
    let head = store.head();
    let mut dev = store.into_device();
    let at = head.block as usize * 4096;
    dev.as_bytes_mut()[at] ^= 0xff;
    let mut store = Store::open(dev).unwrap();
    assert!(store.degraded());
    assert_eq!(store.read_file("v").unwrap(), b"one");
    // The rejected superblock (sequence 3, slot B) is erased, so its freed objects can be
    // reused without a later open picking it again.
    let dev = store.into_device();
    let b = SUPERBLOCK_B as usize * 4096;
    assert!(dev.as_bytes()[b..b + 4096].iter().all(|&x| x == 0));
    let store = Store::open(dev).unwrap();
    assert!(!store.degraded());
    assert_eq!(store.head_commit().message, "one");
}

#[test]
fn damaged_data_is_detected_not_returned() {
    let mut store = fresh(1024);
    let mut tx = store.begin(T0).unwrap();
    tx.write_file("f", &pattern(10_000, 5)).unwrap();
    tx.commit(&meta("f")).unwrap();
    let e = store.entry("f").unwrap().unwrap();
    let mut dev = store.into_device();
    dev.as_bytes_mut()[e.pointer.block as usize * 4096 + 4097] ^= 1;
    // Open walks trees only, so it succeeds; the read catches the damage.
    let mut store = Store::open(dev).unwrap();
    assert_eq!(
        store.read_file("f"),
        Err(Error::Corrupt("object ID mismatch"))
    );
}

#[test]
fn superblock_in_the_wrong_slot_is_ignored() {
    // Sequence 1 belongs in slot B. A copy in A is not a valid candidate: if it were the
    // only one, the next commit would overwrite it.
    let store = fresh(1024);
    let sb = store.superblock().clone();
    let block = sb.encode();
    assert!(Superblock::decode(&block).is_some());
    let mut dev = store.into_device();
    let (a, b) = (SUPERBLOCK_A as usize * 4096, SUPERBLOCK_B as usize * 4096);
    dev.as_bytes_mut()[a..a + 4096].copy_from_slice(&block);
    let dev = Store::open(dev).unwrap().into_device();
    let mut dev = dev;
    dev.as_bytes_mut()[b..b + 4096].fill(0);
    assert_eq!(Store::open(dev).err(), Some(Error::NotAVolume));
}

#[test]
fn no_space_is_an_error_and_leaves_the_head() {
    let mut store = fresh(512);
    let head = store.head();
    let free = store.free_blocks();
    let mut tx = store.begin(T0).unwrap();
    let mut err = None;
    for i in 0..1000 {
        if let Err(e) = tx.write_file(&format!("{i}"), &pattern(CHUNK_SIZE, i as u8)) {
            err = Some(e);
            break;
        }
    }
    assert_eq!(err, Some(Error::NoSpace));
    drop(tx);
    assert_eq!(store.head(), head);
    assert_eq!(store.free_blocks(), free);
}

#[test]
fn transaction_sees_its_own_changes_and_head_does_not() {
    let mut store = fresh(1024);
    let mut tx = store.begin(T0).unwrap();
    tx.mkdir("a").unwrap();
    tx.write_file("a/b", b"tx").unwrap();
    assert_eq!(tx.stat("a/b").unwrap().size, 2);
    assert_eq!(names(&tx.list("a").unwrap()), ["b"]);
    tx.commit(&meta("1")).unwrap();
    let mut tx = store.begin(T0 + 1).unwrap();
    tx.write_file("a/b", b"changed").unwrap();
    assert_eq!(tx.read_file("a/b").unwrap(), b"changed");
    drop(tx);
    assert_eq!(store.read_file("a/b").unwrap(), b"tx");
}

#[test]
fn unchanged_commit_reuses_the_root_tree() {
    let mut store = fresh(1024);
    let root = store.head_commit().root;
    let tx = store.begin(T0 + 5).unwrap();
    tx.commit(&meta("nothing")).unwrap();
    assert_eq!(store.head_commit().root, root);
    assert_eq!(store.head_commit().new_bytes, 4096);
    let long = "x".repeat(1025);
    let tx = store.begin(T0 + 6).unwrap();
    assert_eq!(tx.commit(&meta(&long)), Err(Error::TooLong));
}

/// A RAM device whose flushes and writes can be made to fail, and that counts flushes.
struct FlakyFlush {
    ram: RamDevice,
    fail_flush: bool,
    /// Fail the write after this many more succeed.
    fail_write_after: Option<u32>,
    flushes: u32,
    reads: u64,
}

impl FlakyFlush {
    fn new(blocks: u64) -> Self {
        FlakyFlush {
            ram: RamDevice::new(blocks),
            fail_flush: false,
            fail_write_after: None,
            flushes: 0,
            reads: 0,
        }
    }
}

impl BlockDevice for FlakyFlush {
    fn block_count(&self) -> u64 {
        self.ram.block_count()
    }
    fn read(&mut self, index: u64, buf: &mut Block) -> core::result::Result<(), DeviceError> {
        self.reads += 1;
        self.ram.read(index, buf)
    }
    fn write(&mut self, index: u64, buf: &Block) -> core::result::Result<(), DeviceError> {
        match self.fail_write_after {
            Some(0) => return Err(DeviceError::Io),
            Some(n) => self.fail_write_after = Some(n - 1),
            None => {}
        }
        self.ram.write(index, buf)
    }
    fn flush(&mut self) -> core::result::Result<(), DeviceError> {
        if self.fail_flush {
            return Err(DeviceError::Io);
        }
        self.flushes += 1;
        Ok(())
    }
}

#[test]
fn released_blocks_wait_for_a_flush() {
    let mut store = Store::mkfs(FlakyFlush::new(1024), MkfsOptions::default()).unwrap();
    let used = store.used_blocks();
    store.dev.fail_flush = true;
    let mut tx = store.begin(T0).unwrap();
    tx.write_file("f", &pattern(10_000, 1)).unwrap();
    tx.abort();
    // The aborted writes may still be in flight: their 3 blocks stay in use.
    assert_eq!(store.used_blocks(), used + 3);
    store.dev.fail_flush = false;
    let tx = store.begin(T0 + 1).unwrap();
    tx.commit(&meta("flushed")).unwrap();
    // The commit's flush drained them; only the new commit block remains.
    assert_eq!(store.used_blocks(), used + 1);
}

#[test]
fn damaged_blob_is_not_shared_by_dedup() {
    let mut store = fresh(1024);
    let data = pattern(5000, 8);
    let mut tx = store.begin(T0).unwrap();
    tx.write_file("f", &data).unwrap();
    tx.commit(&meta("f")).unwrap();
    let e = store.entry("f").unwrap().unwrap();
    let mut dev = store.into_device();
    dev.as_bytes_mut()[e.pointer.block as usize * 4096] ^= 1;
    let mut store = Store::open(dev).unwrap();
    let mut tx = store.begin(T0 + 1).unwrap();
    tx.write_file("g", &data).unwrap();
    tx.commit(&meta("g")).unwrap();
    assert_eq!(store.read_file("g").unwrap(), data);
    assert_ne!(store.entry("g").unwrap().unwrap().pointer, e.pointer);
    assert!(matches!(store.read_file("f"), Err(Error::Corrupt(_))));
}

#[test]
fn exhausted_sequence_refuses_to_commit() {
    let store = fresh(1024);
    let mut sb = store.superblock().clone();
    sb.sequence = u64::MAX;
    let mut dev = store.into_device();
    let b = SUPERBLOCK_B as usize * 4096;
    dev.as_bytes_mut()[b..b + 4096].copy_from_slice(&sb.encode());
    let mut store = Store::open(dev).unwrap();
    let head = store.head();
    let used = store.used_blocks();
    let tx = store.begin(T0).unwrap();
    assert!(matches!(tx.commit(&meta("x")), Err(Error::Corrupt(_))));
    assert_eq!(store.head(), head);
    assert_eq!(store.used_blocks(), used);
}

#[test]
fn ram_device_rejects_huge_block_numbers() {
    let mut dev = RamDevice::new(4);
    let mut buf = [0; BLOCK_SIZE];
    for index in [4, usize::MAX as u64 / BLOCK_SIZE as u64, u64::MAX] {
        assert_eq!(dev.read(index, &mut buf), Err(DeviceError::OutOfRange));
        assert_eq!(dev.write(index, &buf), Err(DeviceError::OutOfRange));
    }
}

#[test]
fn verification_checks_lengths() {
    let tree = Tree::default();
    let mut ptr = Pointer {
        id: tree.id(),
        block: 1,
        len: 5,
        kind: Kind::Tree,
    };
    assert!(format::decode_verified::<Tree>(&ptr, &tree.encode()).is_err());
    ptr.len = 4;
    assert!(format::decode_verified::<Tree>(&ptr, &tree.encode()).is_ok());
    let big = vec![0u8; 65_537];
    let blob = Pointer {
        id: blob_id(&big),
        block: 1,
        len: 65_537,
        kind: Kind::Blob,
    };
    assert!(format::verify_blob(&blob, &big).is_err());
    // A refs object past the payload limit does not decode.
    let refs = Refs {
        grafts: (0..820u32)
            .map(|i| {
                let mut id = [0; 32];
                id[..4].copy_from_slice(&i.to_be_bytes());
                format::Graft {
                    commit: Id(id),
                    parent: None,
                }
            })
            .collect(),
        ..Refs::default()
    };
    let bytes = refs.encode();
    assert!(bytes.len() > 65_536);
    assert!(Refs::decode(&bytes).is_err());
}

#[test]
fn rename_keeps_paths_within_the_depth_limit() {
    let mut store = fresh(2048);
    let chain: Vec<&str> = vec!["d"; 63];
    let mut tx = store.begin(T0).unwrap();
    for i in 1..=63 {
        tx.mkdir(&chain[..i].join("/")).unwrap();
    }
    tx.mkdir("s").unwrap();
    tx.write_file("s/f", b"x").unwrap();
    tx.mkdir("e").unwrap();
    let deep = format!("{}/s", chain.join("/"));
    assert_eq!(tx.rename("s", &deep), Err(Error::PathTooDeep));
    tx.commit(&meta("tree")).unwrap();
    // The same check for a directory that is still only on disk.
    let mut tx = store.begin(T0 + 1).unwrap();
    assert_eq!(tx.rename("s", &deep), Err(Error::PathTooDeep));
    // An empty directory fits at depth 64.
    tx.rename("e", &deep).unwrap();
    tx.commit(&meta("moved")).unwrap();
    assert_eq!(store.stat(&deep).unwrap().kind, EntryKind::Dir);
}

#[test]
fn damaged_new_tree_falls_back_to_the_previous_commit() {
    let mut store = fresh(1024);
    let mut tx = store.begin(T0).unwrap();
    tx.write_file("v", b"one").unwrap();
    tx.commit(&meta("one")).unwrap();
    let mut tx = store.begin(T0 + 1).unwrap();
    tx.mkdir("d").unwrap();
    tx.write_file("d/f", b"two").unwrap();
    tx.commit(&meta("two")).unwrap();
    let d = store.entry("d").unwrap().unwrap();
    let mut dev = store.into_device();
    dev.as_bytes_mut()[d.pointer.block as usize * 4096] ^= 1;
    let mut store = Store::open(dev).unwrap();
    assert!(store.degraded());
    assert_eq!(store.head_commit().message, "one");
    assert_eq!(store.stat("d"), Err(Error::NotFound));
}

#[test]
fn overwritten_data_is_reclaimed_before_running_out_of_space() {
    let mut store = fresh(512);
    let mut tx = store.begin(T0).unwrap();
    for i in 0..600u32 {
        let len = 4000 + (i % 90) as usize;
        tx.write_file("f", &pattern(len, i as u8)).unwrap();
    }
    tx.commit(&meta("many")).unwrap();
    assert_eq!(store.read_file("f").unwrap().len(), 4000 + 599 % 90);
}

#[test]
fn open_needs_a_working_flush() {
    let store = Store::mkfs(FlakyFlush::new(1024), MkfsOptions::default()).unwrap();
    let mut dev = store.into_device();
    dev.fail_flush = true;
    assert_eq!(Store::open(dev).err(), Some(Error::Device(DeviceError::Io)));
}

#[test]
fn a_commit_flushes_twice_and_no_more() {
    let mut store = Store::mkfs(FlakyFlush::new(1024), MkfsOptions::default()).unwrap();
    store.dev.flushes = 0;
    let mut tx = store.begin(T0).unwrap();
    tx.write_file("f", b"x").unwrap();
    tx.commit(&meta("f")).unwrap();
    assert_eq!(store.dev.flushes, 2);
    let mut tx = store.begin(T0 + 1).unwrap();
    tx.read_file("f").unwrap();
    drop(tx);
    assert_eq!(store.dev.flushes, 2);
}

#[test]
fn a_failed_write_keeps_its_range_until_flushed() {
    let mut store = Store::mkfs(FlakyFlush::new(1024), MkfsOptions::default()).unwrap();
    let used = store.used_blocks();
    let mut tx = store.begin(T0).unwrap();
    tx.store.dev.fail_write_after = Some(1);
    assert_eq!(
        tx.write_file("f", &pattern(8000, 2)),
        Err(Error::Device(DeviceError::Io))
    );
    // The 2-block range stays reserved: its first write may still land.
    assert_eq!(tx.store.used_blocks(), used + 2);
    tx.store.dev.fail_write_after = None;
    tx.abort();
    assert_eq!(store.used_blocks(), used);
}

#[test]
fn commit_reclaims_overwritten_data_when_the_last_blocks_run_out() {
    let mut store = fresh(512);
    // Leave exactly one block for the root tree; the commit needs one of the dropped ones.
    let writes = store.free_blocks() - 1;
    let mut tx = store.begin(T0).unwrap();
    for i in 0..writes {
        tx.write_file("f", &pattern(100, i as u8).repeat(1 + (i / 256) as usize))
            .unwrap();
    }
    tx.commit(&meta("tight")).unwrap();
    assert!(store.read_file("f").is_ok());
}

#[test]
fn chunk_list_must_match_the_file_size() {
    let mut store = fresh(1024);
    let mut tx = store.begin(T0).unwrap();
    tx.write_file("v", b"one").unwrap();
    tx.commit(&meta("one")).unwrap();
    // Hand-build a commit whose tree says 65 538 bytes for chunks holding 65 537.
    let mut pending = Vec::new();
    let data = pattern(CHUNK_SIZE + 1, 3);
    let list = store.write_file_data(&data, &mut pending).unwrap();
    let mut root: Tree = store
        .read_object(&store.head_commit().root.clone())
        .unwrap();
    root.entries.push(Entry {
        name: String::from("w"),
        kind: EntryKind::File,
        mtime: T0,
        size: CHUNK_SIZE as u64 + 2,
        pointer: list,
    });
    let root = store.write_object(&root, &mut pending).unwrap();
    let head = store.head();
    store
        .finish_commit(root, Some(head), &mut pending, &meta("bad"), T0 + 1)
        .unwrap();
    let store = reopen(store);
    assert!(store.degraded());
    assert_eq!(store.head_commit().message, "one");
}

#[test]
fn repaired_chunks_reach_new_chunk_lists() {
    let mut store = fresh(1024);
    let data = pattern(2 * CHUNK_SIZE + 10, 6);
    let mut tx = store.begin(T0).unwrap();
    tx.write_file("f", &data).unwrap();
    tx.commit(&meta("f")).unwrap();
    let e = store.entry("f").unwrap().unwrap();
    let list: ChunkList = store.read_object(&e.pointer).unwrap();
    let mut dev = store.into_device();
    dev.as_bytes_mut()[list.chunks[0].block as usize * 4096] ^= 1;
    let mut store = Store::open(dev).unwrap();
    let mut tx = store.begin(T0 + 1).unwrap();
    tx.write_file("g", &data).unwrap();
    tx.commit(&meta("g")).unwrap();
    assert_eq!(store.read_file("g").unwrap(), data);
    assert_ne!(store.entry("g").unwrap().unwrap().pointer, e.pointer);
    let store = reopen(store);
    assert!(!store.degraded());
}

#[test]
fn mkfs_needs_a_working_flush() {
    let mut dev = FlakyFlush::new(1024);
    dev.fail_flush = true;
    assert_eq!(
        Store::mkfs(dev, MkfsOptions::default()).err(),
        Some(Error::Device(DeviceError::Io))
    );
}

#[test]
fn flush_reports_failure_and_drains() {
    let mut store = Store::mkfs(FlakyFlush::new(1024), MkfsOptions::default()).unwrap();
    let used = store.used_blocks();
    store.dev.fail_flush = true;
    let mut tx = store.begin(T0).unwrap();
    tx.write_file("f", b"x").unwrap();
    tx.abort();
    assert_eq!(store.flush(), Err(Error::Device(DeviceError::Io)));
    assert_eq!(store.used_blocks(), used + 1);
    store.dev.fail_flush = false;
    store.flush().unwrap();
    assert_eq!(store.used_blocks(), used);
}

#[test]
fn depth_check_reads_shared_subtrees_once() {
    let mut store = Store::mkfs(FlakyFlush::new(1024), MkfsOptions::default()).unwrap();
    // 19 levels, each holding two names for the same subtree: 2^19 paths, 20 trees.
    let mut pending = Vec::new();
    let mut sub = store.write_object(&Tree::default(), &mut pending).unwrap();
    for _ in 0..19 {
        let entry = |name: &str| Entry {
            name: String::from(name),
            kind: EntryKind::Dir,
            mtime: T0,
            size: 0,
            pointer: sub,
        };
        sub = store
            .write_object(
                &Tree {
                    entries: vec![entry("a"), entry("b")],
                },
                &mut pending,
            )
            .unwrap();
    }
    let dir = |name: &str, pointer| Entry {
        name: String::from(name),
        kind: EntryKind::Dir,
        mtime: T0,
        size: 0,
        pointer,
    };
    let empty = store.write_object(&Tree::default(), &mut pending).unwrap();
    let root = Tree {
        entries: vec![dir("e", empty), dir("s", sub)],
    };
    let root = store.write_object(&root, &mut pending).unwrap();
    let head = store.head();
    store
        .finish_commit(root, Some(head), &mut pending, &meta("shared"), T0)
        .unwrap();
    let mut tx = store.begin(T0 + 1).unwrap();
    tx.store.dev.reads = 0;
    tx.rename("s", "e/s").unwrap();
    assert!(tx.store.dev.reads < 200, "{} reads", tx.store.dev.reads);
    tx.commit(&meta("moved")).unwrap();
    assert_eq!(store.stat("e/s/a/b/a").unwrap().kind, EntryKind::Dir);
}

/// P5.5: appending gives the same file, layout and IDs included, as writing the whole contents
/// at once, across the blob/chunk-list boundary and chunk boundaries; ranges read only what
/// they cover.
#[test]
fn appends_match_whole_writes_and_ranges_read_slices() {
    let mut s = fresh(4096);
    let data: Vec<u8> = (0..(3 * CHUNK_SIZE + 123))
        .map(|i| (i * 7 % 251) as u8)
        .collect();
    let cuts = [
        0,
        10,
        CHUNK_SIZE - 5,
        CHUNK_SIZE,
        CHUNK_SIZE + 1,
        2 * CHUNK_SIZE + 9,
        data.len(),
    ];
    let mut tx = s.begin(T0 + 1).unwrap();
    for w in cuts.windows(2) {
        tx.append_file("a", &data[w[0]..w[1]]).unwrap();
    }
    tx.write_file("b", &data).unwrap();
    assert_eq!(tx.read_file("a").unwrap(), data, "seen by the transaction");
    tx.commit(&meta("append")).unwrap();
    let (a, b) = (
        s.entry("a").unwrap().unwrap(),
        s.entry("b").unwrap().unwrap(),
    );
    assert_eq!(a.pointer.id, b.pointer.id);
    assert_eq!((a.size, a.pointer.kind), (b.size, b.pointer.kind));
    for (offset, len) in [
        (0, 10),
        (CHUNK_SIZE as u64 - 3, 6),
        (5, 3 * CHUNK_SIZE),
        (data.len() as u64 - 1, 9),
        (data.len() as u64 + 5, 4),
    ] {
        let (got, size) = s.read_range("a", offset, len).unwrap();
        assert_eq!(size, data.len() as u64);
        let start = (offset as usize).min(data.len());
        let end = (start + len).min(data.len());
        assert_eq!(got, &data[start..end], "offset {offset} len {len}");
    }
    let mut tx = s.begin(T0 + 2).unwrap();
    tx.append_file("new", b"x").unwrap();
    tx.mkdir("d").unwrap();
    assert_eq!(tx.append_file("d", b"x"), Err(Error::IsADirectory));
    assert_eq!(tx.append_file("missing/f", b"x"), Err(Error::NotFound));
    tx.commit(&meta("more")).unwrap();
    assert_eq!(s.read_file("new").unwrap(), b"x");
    assert_eq!(s.read_range("d", 0, 1), Err(Error::IsADirectory));
}

#[test]
fn commit_within_refuses_a_commit_over_its_limit_and_frees_it() {
    let mut s = fresh(1024);
    let head = s.head();
    let used = s.used_blocks();
    fn stage(s: &mut Store<RamDevice>) -> Transaction<'_, RamDevice> {
        let mut tx = s.begin(T0 + 1).unwrap();
        tx.mkdir("d").unwrap();
        tx.write_file("d/f", &pattern(20_000, 9)).unwrap();
        tx
    }
    // 20 000 bytes take five blocks of data alone.
    let tx = stage(&mut s);
    assert_eq!(
        tx.commit_within(&meta("big"), 5 * BLOCK_SIZE as u64),
        Err(Error::OverLimit)
    );
    assert_eq!((s.head(), s.used_blocks()), (head, used));
    assert!(!s.poisoned());
    // The exact size passes; one byte less does not.
    stage(&mut s).commit_within(&meta("big"), u64::MAX).unwrap();
    let exact = s.head_commit().new_bytes;
    let mut t = fresh(1024);
    assert_eq!(
        stage(&mut t).commit_within(&meta("big"), exact - 1),
        Err(Error::OverLimit)
    );
    stage(&mut t).commit_within(&meta("big"), exact).unwrap();
    assert_eq!(t.read_file("d/f").unwrap(), pattern(20_000, 9));
}
