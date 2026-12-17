# ADR-0007: vstore on-disk format, version 1

- **Status:** Proposed (2026-12-17); accepted when the maintainer approves the P5.1 PR
- **Deciders:** maintainer
- **Related:** P5.1 (#84), P5.2–P5.6 (#85–#89), epic #83; [`docs/vstore-format.md`](../vstore-format.md),
  PLAN §3.3 B, ADR-0006 (shared frames for bulk data)

## Context

Phase 5 builds the versioned object store, one of CarvOS's four pillars. PLAN §3.3 B sketches it:
log-structured, copy-on-write and content-addressed; A/B superblocks at sector 0 and 1 MiB;
64 KiB blobs, trees and commits carrying provenance; BLAKE3 IDs with deduplication; "append-only
segments plus a garbage collector" with a retention policy. P5.2–P5.4 implement it as a pure,
host-tested crate, P5.5 as a service on `blkd`, and P5.6 formats `data.img` from the host, so
three implementations-in-waiting need one exact byte layout before any code lands. The sketch
leaves open the questions that decide crash safety and complexity:

1. **How does a reader find an object from its ID?** A pure content address needs an
   ID → location index on disk, and that index is itself mutable state that must be crash-safe.
2. **How is free space tracked?** An on-disk segment table or bitmap is a second structure that
   must change atomically with every commit.
3. **How does GC drop old commits** when commits are immutable and each names its parent by hash?
4. **What block size, and what limits** on files and directories?

## Decision

Adopt the format in `docs/vstore-format.md` as **version 1**. Its choices, and where they refine
§3.3 B:

1. **Pointers carry locations; IDs do not.** Objects refer to each other with a 48-byte pointer
   (ID, first block, length, kind). The ID is BLAKE3 over kind, length and the payload with every
   embedded pointer's block field zeroed, so it depends on content alone: identical data or
   directories hash equal on any volume, while reads need no index. Every read is verified against
   the ID, which doubles as the per-object checksum §12 of the plan asks for.
2. **Free space is derived, not stored.** Free = every data block the current superblock cannot
   reach. Open walks the reachable set once (trees only; blobs are never read) to rebuild the
   free map and the dedup index in memory. A next-fit allocator keeps writes mostly sequential,
   which is what "append-only segments" was for, without a segment table. A crash can only leak
   blocks that are already free, so there is no fsck.
3. **Commits are atomic through the A/B superblocks.** New objects go only into blocks
   unreachable from the current state, are flushed, then the superblock with the next sequence
   number overwrites the older slot (even → A at block 0, odd → B at block 256 = 1 MiB) and is
   flushed. Open takes the newest slot that passes its checksum and whose head verifies.
4. **GC is retention plus grafts.** GC picks the commits to keep (head, snapshots, everything
   younger than `keep_all_secs`, then one per UTC day for `keep_daily_secs` or forever) and
   writes a `Refs` object whose *grafts* give each kept commit's next older kept commit. Dropped
   commits and whatever only they reached fall out of the reachable set, which *is* the free
   space, so GC cannot free a reachable object by construction. Commits are never edited.
5. **4 KiB blocks, 64 KiB fixed chunks, flat chunk lists, 64 KiB trees.** One block is one `blkd`
   buffer (8 sectors). A file ≤ 64 KiB is one blob; a larger one is a single chunk list (up to
   1365 chunks, ≈ 85 MiB). A directory is one tree object (≈ 850 short names). The head commit
   lives in the superblock; snapshots, retention policy and grafts in `Refs`.
6. **Provenance and quota fields are in the commit:** principal (badge uid), program hash (from
   `svcmgr`), budget id and `new_bytes`, the space the commit newly allocated, which is what P5.5
   charges to the writer's budget.

Changes to the format after acceptance bump the superblock `version` and need a new ADR.

## Alternatives considered

- **Pure content addressing with an on-disk index** (git-style loose objects, or a B-tree from
  ID to location). Clean IDs, but the index is a second copy-on-write structure that every commit
  must update atomically, plus lookups on every read. Pointers with locations get the same IDs
  (the hash view zeroes locations) with none of that.
- **IDs over the raw payload including locations.** Simplest to hash, but the same directory
  would hash differently on two volumes and after any rewrite, breaking cross-volume comparison
  and later sync. Zeroing locations in the hash view costs a few lines.
- **A persistent free-space bitmap or segment table.** Makes open O(1) instead of a walk, but it
  must be committed atomically with the data and is the classic source of leaks and double
  allocation after a crash. At the 64 MiB disk this phase targets, the open walk is cheap; a
  persistent space map can come in a later version as a cache that is rebuilt when in doubt.
- **A log-cleaning (segment-compacting) GC.** Moving live objects would change their locations
  and so every pointer above them, up through all retained history. Not worth it before
  fragmentation is shown to matter.
- **Rewriting history to drop commits** (re-hashing kept commits with new parents). Violates
  "history is never rewritten" and changes the IDs snapshots and logs refer to; grafts keep IDs
  stable.
- **512-byte blocks.** Matches the sector size, but costs 8× the pointers and allocator state, and
  `blkd` already moves 4 KiB per request.
- **Content-defined chunking now.** Better deduplication of edited large files; PLAN §3.3 already
  defers it to a later format version, and fixed chunks make offset lookup trivial.

## Consequences

- P5.2 can implement the whole format against a `BlockDevice` trait (read, write, flush; 4 KiB
  blocks) with test vectors from the spec, and P5.3's crash proptest checks one precise rule:
  open returns exactly the last state whose final superblock flush completed.
- No fsck, no free-map recovery and no index to repair; a corrupt object is detected on read by
  its ID and reported, never returned.
- Opening a volume walks its retained trees, so open time grows with history and directory
  count. Acceptable for v1; a later version can add a persistent space map.
- Version-1 limits (≈ 85 MiB files, ≈ 850 entries per directory, 64-component paths) are hard
  errors until a later version adds nested chunk lists and split trees.
- Every history walk (log, undo, GC) must apply grafts; reading a commit's `parent` field
  directly is a bug once GC has run.
- Paths are resolved downward only (no `..` entries, no parent links), which is what lets P5.5
  attenuate a directory capability to a subtree.
- No change to `docs/abi.md` or `carv-abi`: the store sits behind `blkd`'s existing IPC API.
