# ADR-0008: vstore v1 writer rules for GC, snapshots and space

- **Status:** Proposed (P5.4, PR #185; accepted when the maintainer merges it)
- **Deciders:** maintainer
- **Related:** ADR-0007 (vstore on-disk format v1), [`docs/vstore-format.md`](../vstore-format.md)
  §9 and §12, P5.4 (#87)

## Context

ADR-0007 fixed the on-disk format and its GC model: the retention policy names the commits to
keep, and a `Refs` object holds the snapshots and the grafts that step over dropped commits.
Building GC in P5.4 exposed three facts that the format alone does not settle:

- `Refs` is one object, at most 64 KiB. Each graft takes 80 bytes and each snapshot entry up to
  121, so a policy that keeps many scattered commits (daily retention "forever", clocks that jump,
  many snapshots) can need more grafts than one object holds. GC would then fail and free nothing.
- GC, deleting a snapshot and changing the policy must all write a new `Refs` *before* anything
  becomes free (format §8). On a volume that ordinary writes filled up, there is no room for that
  write, so the volume could never be collected.
- Free space is only reclaimed in place (ADR-0007 rejected a compacting GC), so after GC a full
  volume's free space can be scattered in holes shorter than a multi-block `Refs`.

## Decision

These are rules for writers. The encoding does not change, so the superblock `version` stays 1:
every v1 reader opens what these writers produce, and these writers open every valid v1 volume.

1. **At most 64 snapshots.** A writer refuses a 65th (`TooManySnapshots`). A v1 volume that
   another writer gave more snapshots still opens; it only takes no new ones until it is under
   the cap.
2. **`Refs` keeps room for every snapshot.** GC sizes `Refs` as if all 64 snapshot entries were
   at their largest, so taking, renaming or recreating a snapshot never fails for size. A
   snapshot needs no graft room of its own: it names a retained commit, whose graft is already
   there. That leaves room for about 720 grafts.
3. **The policy is an upper bound when `Refs` would overflow.** If keeping everything the policy
   asks for needs more grafts than fit, GC gives up kept commits, oldest first: the daily tier
   before the keep-all window, and no more than needed. The head and the snapshots are always
   kept, and they alone always fit. This amends ADR-0007 decision 4, which assumed the kept set
   always fits.
4. **A reserve for metadata.** Ordinary writes keep out of one contiguous run of 16 free blocks,
   the size of the largest object. Only `Refs` updates that free space or do not grow (GC,
   deleting a snapshot, changing the policy) may use it, so a full volume can still be given a
   shorter policy and collected. When GC freed only shorter holes, the longest free run serves as
   the reserve instead. On such a nearly full, fragmented volume, GC also keeps `Refs` within half
   of that run, so the next update of the same size fits in the other half. The update after that
   fits in the run the first `Refs` freed.

## Alternatives considered

- **A chain of `Refs` objects** (or a graft tree), so grafts are unbounded. This needs a new
  object layout, so a format version 2. The cap is not reached by the default policy (7 days,
  then 90 daily commits), so it can wait until a real need appears.
- **Failing GC when the kept set does not fit.** That is simple and honest, but it leaves a
  volume that can never be collected under its own policy, which is worse than keeping fewer old
  commits.
- **Dropping only the daily tier.** Clocks that jump back and forth can make the keep-all window
  itself sparse. Then GC still could not fit, and the review of P5.4 showed such a case.
- **A persistent reserved region in the format.** It would guarantee metadata space up front,
  but it is a format change and another structure to keep consistent. An in-memory policy over
  the derived free map does the same job for a single writer.
- **Compaction (moving live objects to merge holes).** This is the full answer to fragmentation,
  but ADR-0007 rejected it for v1, since moved objects change every pointer above them.

## Consequences

- GC never fails for `Refs` size, and a volume that writes filled up can still be collected.
- A user who asks for daily retention forever, or whose clock jumps, may lose the oldest commits
  that the policy names. `log` simply ends earlier, and `undo` past that point is `NotFound`.
- Without compaction, a nearly full volume whose free space is all in short holes can still
  refuse an object larger than its longest hole. That includes a `Refs` that GC wants to grow, in
  which case GC reports `NoSpace` and frees nothing until other space frees up.
- Volumes written before this rule have no reserve. None exist outside tests: `data.img` gets
  its first vstore volume in P5.6, after this change.
