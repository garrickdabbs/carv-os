# vstore on-disk format, version 1

- **Status:** Accepted (P5.1, #84, PR #182); decided by [ADR-0007](adr/0007-vstore-on-disk-format-v1.md);
  writer rules for GC, snapshots and space in [ADR-0008](adr/0008-vstore-v1-gc-and-allocation-rules.md)
- **Implemented by:** `crates/carv-vstore-core` (P5.2–P5.4), the `vstore` service (P5.5) and
  `cargo xtask` mkfs (P5.6)
- **Design source:** [PLAN §3.3 B](PLAN.md#b-versioned-object-store-vstore)

This document is the contract between everything that reads or writes a CarvOS data volume. A
volume written by one conforming implementation must open in any other. Words in **MUST** /
**MUST NOT** are requirements; a decoder that meets anything else refuses the volume (or the one
object) with an error and never panics.

## 1. Model in one paragraph

A volume is a copy-on-write, content-addressed object store. File data is cut into fixed 64 KiB
*blobs*; *trees* list a directory's entries; a *commit* names a root tree, its parent commit and
who made it (principal, program hash, budget). Every object's ID is the BLAKE3 hash of its
content, so identical data is stored once. Objects are never overwritten: a change writes new
objects into free blocks and then flips one of two superblocks (A/B), which is the only write that
makes a commit visible. Free space is every block that the current state cannot reach, so there
is no allocation table to keep consistent, and a crash leaves at worst some unreachable blocks
that are already free.

## 2. Conventions

- All integers are **little-endian**, unsigned unless written `i64`.
- Strings are **UTF-8**, length-prefixed, never NUL-terminated. Decoders validate them.
- "Hash" is **BLAKE3** in its default (unkeyed) mode with a 32-byte output.
- Times are **Unix seconds** (`i64`, UTC) as `timed` reports them (P4.4).
- Reserved fields and padding **MUST** be written as zero and **MUST** be checked as zero on read,
  so a later version can give them a meaning.

## 3. Device and layout

The store runs on a block device of **4096-byte blocks**. On virtio-blk (512-byte sectors, `blkd`
P4.1) block `b` is sectors `8b … 8b+7`, which is exactly one `blkd` buffer per block.

| Block | Contents |
|---|---|
| 0 | Superblock **A** |
| 256 (byte offset 1 MiB) | Superblock **B** |
| every other block `< total_blocks` | data area: object payloads |

A volume has at least 512 blocks (2 MiB). The default `data.img` (64 MiB) has 16 384.

Besides read and write the device needs one more operation, **flush**, after which every write
issued before it is durable. A read returns the latest data written to the block, flushed or not.
A crash may lose, reorder or tear (at sector granularity) the writes that were not yet flushed;
§8 is built on exactly that assumption. Whoever takes over a device flushes it before reusing a
block, so that a write the previous owner left in flight cannot land on new data (mkfs and open
both start with a flush).

## 4. Object pointers

Objects refer to each other with a fixed 48-byte **pointer**:

| Offset | Size | Field | Meaning |
|---|---|---|---|
| 0 | 32 | `id` | object ID (§5) |
| 32 | 8 | `block` | first block of the payload; `0` when `len` is 0 |
| 40 | 4 | `len` | payload length in bytes, at most 65 536 |
| 44 | 1 | `kind` | object kind (§6) |
| 45 | 3 | reserved | zero |

The **null pointer** is 48 zero bytes (used for "no parent"). No real object has an all-zero ID.

A payload of `len` bytes occupies `ceil(len / 4096)` **contiguous** blocks starting at `block`;
bytes after `len` in the last block are padding (written as zero, ignored on read). A zero-length
payload occupies no blocks. A pointer whose blocks reach a superblock or `total_blocks` is invalid.

Pointers carry the location, so reading never needs an index. The ID still covers only content
(§5), so the same file has the same ID on every volume.

## 5. Object IDs and verification

```
id = BLAKE3( kind: u8  ||  len: u32  ||  hash_view(payload) )
```

`hash_view(payload)` is the payload with the `block` field of **every pointer embedded in it**
replaced by eight zero bytes; for a blob it is the payload itself. Locations therefore never
change an ID, and two trees with the same entries have the same ID wherever their children live.

A reader **MUST** recompute the ID of every object it reads and compare it with the pointer that
led there; this is the checksum on every object. A mismatch (bit rot, a torn write, a wrong
`block`) is an error naming the pointer, never a silent read.

Test vectors (hex):

| Object | ID |
|---|---|
| empty blob (kind 1, `len` 0) | `7784b17d1d8ff658cfe8f0e111316a964c95233a486ccbdfaf86539c9e3e3a30` |
| blob `"hello\n"` (6 bytes) | `682d6bab9123b878735db0e1c02d73997f75609adbd8349d6b62815cd3c2acc7` |
| empty tree (kind 3, payload `00 00 00 00`) | `f6d73ac1efa2c4d89e0a2a3869850671f018be52c2ce2414403a00e486ae54c4` |
| tree with one file `hello.txt` → the `"hello\n"` blob, `mtime` 1797379200, flags 0 | `7164c1617dd04a45f175141f942c4d97af45eb23202fcac692af970680b054ad` |

## 6. Objects

Every payload is at most **65 536 bytes**. An encoder **MUST** produce the canonical form given
here (it is what makes equal content hash equal) and a decoder **MUST** refuse anything else:
unsorted or duplicate names, wrong sizes, trailing bytes, non-zero reserved fields.

| Kind | Name | Payload |
|---|---|---|
| 1 | `Blob` | raw file bytes, 0–65 536 |
| 2 | `ChunkList` | the blobs of a file larger than 64 KiB |
| 3 | `Tree` | one directory |
| 4 | `Commit` | one version of the whole volume |
| 5 | `Refs` | snapshots, retention policy, history grafts |

Other kinds are reserved; a version-1 decoder refuses them.

### 6.1 Files: `Blob` and `ChunkList`

Files are cut at fixed 64 KiB boundaries (content-defined chunking is a later format version).

- A file of **0–65 536 bytes** is one `Blob` holding all of it. The empty file is the empty blob.
- A larger file is a `ChunkList`: `count: u32` (≥ 2) followed by `count` pointers to blobs. Every
  blob but the last is exactly 65 536 bytes; the last is 1–65 536. Byte `o` of the file is
  therefore in chunk `o / 65536`, found without reading the others.

A `ChunkList` holds at most 1365 pointers, so a version-1 file is at most 1365 × 64 KiB
(≈ 85 MiB), more than the 64 MiB data disk. Nested lists are a later version's job.

### 6.2 `Tree`

`count: u32`, then `count` entries sorted by name (byte-wise), names unique:

| Size | Field | Meaning |
|---|---|---|
| 1 | `kind` | 1 = file, 2 = directory |
| 1 | `name_len` | 1–255 |
| 2 | `flags` | reserved, zero in version 1 |
| 8 | `mtime` (`i64`) | last change, Unix seconds |
| 8 | `size` | file size in bytes; 0 for a directory |
| 48 | `pointer` | file: a `Blob` or `ChunkList` matching `size` (§6.1); directory: a `Tree` |
| `name_len` | `name` | UTF-8 |

A name **MUST NOT** contain `/` or NUL and **MUST NOT** be `.` or `..`. There is no parent link:
a path is resolved downwards from the tree a directory capability names, so a holder cannot climb
above it (subtree attenuation, P5.5). Paths are names joined by `/`, at most 64 components.

A tree's payload is limited like any other, so a directory holds up to about 850 entries with
short names (about 200 with 255-byte names); adding past that fails with "directory full".

### 6.3 `Commit`

| Size | Field | Meaning |
|---|---|---|
| 48 | `root` | pointer to the root `Tree` |
| 48 | `parent` | previous commit, or null for the first one |
| 8 | `time` (`i64`) | when it was committed |
| 8 | `principal` | the uid from the writer's IPC badge (0 = the system, e.g. mkfs) |
| 32 | `program` | BLAKE3 of the writing program's binary as `svcmgr` recorded it at spawn; zero when unknown |
| 8 | `budget` | id of the Budget charged for the write (0 = none) |
| 8 | `new_bytes` | bytes newly allocated by this commit, `4096 ×` new blocks (deduplicated objects cost 0) |
| 2 | `message_len` | 0–1024 |
| `message_len` | `message` | UTF-8 |

Commits form a chain from the head back to the first commit. Undo, revert and GC never edit a
commit: undo writes a new commit whose tree equals an older one (history is append-only).
`new_bytes` is what the service charges to the writer's storage budget (P5.5) and what `log` can
show.

### 6.4 `Refs`

| Size | Field | Meaning |
|---|---|---|
| 8 | `keep_all_secs` | keep every commit younger than this (default 604 800 = 7 days) |
| 8 | `keep_daily_secs` | older than `keep_all_secs`, keep one commit per UTC day until it is this old (default 7 776 000 = 90 days); 0 = forever |
| 2 | `snapshot_count` | |
| … | snapshots | sorted by name, unique: `name_len: u8` (1–64), `name`, `commit: pointer`, `time: i64` |
| 4 | `graft_count` | |
| … | grafts | sorted by `commit_id`, unique: `commit_id: [u8; 32]`, `parent: pointer` (null = history ends here) |

A **graft** replaces a commit's parent when walking history; GC (§9) uses it to step over the
commits it dropped. Every reader that follows parents **MUST** apply grafts: the *effective
parent* of commit `c` is `grafts[c.id]` when present, otherwise `c.parent`.

## 7. Superblock

One 4096-byte block, written in full:

| Offset | Size | Field | Meaning |
|---|---|---|---|
| 0 | 8 | `magic` | ASCII `CARVVSTR` |
| 8 | 4 | `version` | 1 |
| 12 | 4 | `block_size` | 4096 |
| 16 | 8 | `total_blocks` | volume size in blocks, ≤ the device's |
| 24 | 8 | `sequence` | incremented by every superblock write; ≥ 1. A volume whose sequence would pass 2⁶⁴ − 1 refuses further commits |
| 32 | 16 | `volume_id` | chosen by mkfs, never changed |
| 48 | 48 | `head` | pointer to the newest `Commit` (never null) |
| 96 | 48 | `refs` | pointer to the `Refs` object (never null) |
| 144 | 8 | `time` (`i64`) | when this superblock was written |
| 152 | 3912 | reserved | zero |
| 4064 | 32 | `checksum` | BLAKE3 of bytes 0–4063 |

A superblock with sequence `s` lives in slot **A when `s` is even and B when `s` is odd**, so a
write always overwrites the *older* of the two.

## 8. Commits and crash consistency

To commit a change (one transaction, however many files it touches):

1. Encode the new objects bottom-up (blobs, chunk lists, trees up to the root, the commit, a new
   `Refs` if it changed) and look each ID up in the dedup index (§10); write only the new ones,
   into free blocks (§9). Nothing reachable from the current superblock is ever overwritten.
2. **Flush.**
3. Write the superblock with `sequence + 1`, the new `head` (and `refs`), to its slot.
4. **Flush.** The commit is now durable and is acknowledged to the caller. While this flush is
   in progress the superblock may or may not have reached the disk, so a crash here can open
   either the previous or the new state; both are complete.

Blocks that a writer gives up (an aborted transaction, an object overwritten within one) may
still have writes in flight. They stay in use until the next successful flush, so a late write
can never land on a block that has been reused since.

To **open** a volume:

1. Flush the device: whoever used it before may have left writes in flight, and blocks are only
   safe to reuse once those are durable.
2. Read both slots. A slot is *valid* when its magic, version, `block_size` and checksum match,
   `total_blocks` fits the device, and its `sequence` belongs in that slot (§7: even in A, odd in
   B). A superblock in the wrong slot is ignored: if it were the only copy, the next write would
   replace it. Because of that rule, the two valid slots never share a sequence.
3. Take the valid slot with the higher `sequence`. Read and verify its `head` commit, that
   commit's root tree and `refs`, then walk its reachable set (§9), which rebuilds the free-space
   map and the dedup index and checks that each chunk list's chunks add up to the file size its
   tree entry gives. If any of that finds corruption, fall back to the other valid slot and
   report the volume as degraded; once that slot passes, erase the rejected superblock and
   flush, because its objects now count as free and reusing them must not make it look valid
   again. No valid slot: not a vstore volume.
4. A commit after a fallback reuses the next sequence number, so it replaces the damaged slot.

Why this is enough: objects for commit `N+1` only go into blocks unreachable from commit `N`, and
are flushed before the superblock that names them. A crash before step 4 completes leaves either
a valid superblock `N+1` (all its objects already durable) or a torn or stale one whose checksum
fails, so open returns exactly `N`; only a crash during step 4 itself may also return `N+1`. A
crash never needs repair: blocks written by the lost
transaction are simply unreachable, hence free. Overwriting objects reachable only from `N-1` is
safe because the superblock that names `N-1` is the one step 3 replaces. This is the property
P5.3's proptest checks: after any simulated crash, `open()` gives exactly the last acknowledged
state, or the commit that was being acknowledged when the crash came.

## 9. Reachability, free space and GC

The **reachable set** of a superblock is: its `refs` object; the head commit and every snapshot's
commit; repeatedly, the effective parent of every commit in the set; and every object a reachable
commit, tree or chunk list points to. Walks deduplicate by pointer (ID and block), so shared
subtrees are read once and blobs are never read at all (their pointers already give their
blocks). Two different pointers whose blocks overlap make the volume corrupt.

**Free space** is every data-area block not covered by a reachable object. It lives only in
memory: open computes it, the writer updates it as it allocates, and a successful commit makes
blocks that just became unreachable free again. An allocator **SHOULD** hand out blocks next-fit
from a cursor that moves forward, so writes stay mostly sequential (the log-structured shape of
PLAN §3.3) without an on-disk segment table. An object needs one contiguous run of up to 16
blocks. When no run fits, the writer first releases what the open transaction wrote but no
longer references (overwritten files, chunks of a failed write) and tries again; only then does
the write fail with "no space". Ordinary writes **SHOULD** leave a small reserve of free blocks
(one contiguous run of 16 in `carv-vstore-core`, as long as the largest object, so
fragmentation cannot eat it) that only `Refs` updates which free space or do not grow (GC,
deleting a snapshot, a new retention policy) may use, so a volume that filled up can still be
given a shorter policy and collected; when GC freed only shorter holes, the longest free run
serves instead (ADR-0008).

**GC** never deletes anything directly. It computes the commits to keep, at a time `now` that the
caller passes:

- the head and every snapshot's commit;
- every commit with `time ≥ now − keep_all_secs`;
- of older commits, the newest one of each UTC day, if `keep_daily_secs` is 0 or the commit's
  `time ≥ now − keep_daily_secs`.

It then writes a new `Refs` whose grafts link each kept commit to the next older kept one on its
effective chain (or end history there), drops grafts for commits no longer kept, and commits that
through §8 as a superblock-only update (no new commit object). That `Refs` must fit in one object
(§12) with room for all 64 snapshot entries at their largest (121 bytes each; a snapshot names
a retained commit, whose graft is already there), so taking, renaming or recreating a snapshot
never fails for size; on a nearly full, fragmented volume it must also fit in half of the
longest free run. If the policy keeps more than that allows, GC gives up kept commits oldest
first, the daily tier before the keep-all window, and no more of them than needed; the head and
the snapshots alone always fit, since a volume holds at most 64 snapshots (ADR-0008). The
dropped commits, and every
object only they reached, fall out of the reachable set and are free from then on. Because free
space is defined *by* reachability, GC cannot free a reachable object.

## 10. Deduplication

The writer keeps an in-memory index from ID to pointer for every reachable object, built by the
open walk, plus every object written since. Before writing an object it looks the ID up and
reuses the existing pointer on a hit, which costs no blocks and adds nothing to `new_bytes`.
Identical file data, identical directories and an undo back to an older tree are all stored once.
An entry leaves the index when its blocks become free (an aborted transaction, a GC), so a hit
never points at reused space. Since the open walk never reads blobs, a blob is read and verified
the first time a write would reuse it; a damaged copy is not shared, a fresh one is written.
A list or tree is shared only when its stored bytes match too: its ID leaves block numbers out,
so an equal ID may still point at an older (damaged) copy of a child that was just rewritten.

## 11. mkfs

A new volume is written as:

1. the empty tree, a `Refs` with the default policy and no snapshots or grafts, and a first commit
   (`parent` null, `principal` 0, `program` zero, `message` `mkfs`) whose root is that tree (or a
   tree mkfs built, e.g. `/system` and `/home` for `data.img`, P5.6);
2. flush; superblock sequence 1 in slot B; zeroes over slot A; flush.

## 12. Limits of version 1

| Limit | Value |
|---|---|
| block size | 4096 bytes |
| object payload | 65 536 bytes |
| file size | 1365 × 64 KiB |
| entries per directory | ≈ 850 (short names) |
| name length | 255 bytes |
| path depth | 64 components |
| commit message | 1024 bytes |
| snapshot name | 64 bytes |
| snapshots | 64 (so `Refs`, with the grafts that keep them, fits in one object) |
| grafts | as many as fit in one `Refs` object beside the snapshot room; GC thins history to fit (§9) |

Open costs one walk of the reachable trees, fine at the 64 MiB disk this phase targets; a
persistent space map, larger trees and nested chunk lists are left to a later format version,
which bumps `version`.
