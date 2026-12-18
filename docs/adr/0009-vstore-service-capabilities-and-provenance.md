# ADR-0009: vstore service — directory capabilities, provenance and storage charges (P5.5)

**Status:** Proposed

## Context

PLAN §3.3 A and B ask for a file service with no global namespace: a process is *handed* a
directory capability and resolves paths below it, can narrow it (read-only, a subtree), and every
commit records *who* (the principal the badge identifies) and *what* (the program hash `svcmgr`
recorded). Three things in ABI v1 shape how that can be built without changing the kernel:

1. A badge is one `u64` on a capability. It cannot carry a 32-byte program hash, and `vstore`
   has no way to ask the kernel which process sent a message.
2. Only a holder of a CSpace capability can make a badged copy of an endpoint (`CSPACE_COPY`,
   ADR-0005), and a service gets no capability to its own CSpace.
3. ABI v1 cannot delete a single capability: `DESTROY` destroys the object itself.

## Decision

- **Identity table.** `svcmgr` keeps a 4 KiB Frame, written only by itself, with one 64-byte entry
  per configured service: the current run's badge, its principal (`principal=<uid>`, default 0),
  a budget id (the service's index + 1), a storage limit (`storage=<n>`) and the BLAKE3 of its
  binary. It writes an entry before starting the run, badge word last, and clears it as soon as
  the run ends or fails to start, so a minting server stops honouring that badge at once. A service configured with
  `mint` gets that Frame read-only, so it can map a badge to an identity without trusting the
  client. The layout is `svcmgr::identity`, user-space convention like the initrd format.
- **Minting.** A `mint` service also gets its served endpoint with `GRANT` and, through the new
  `carv_rt::spawn::Spec::own_cspace`, a write-only capability to its own CSpace (of the largest
  size, 1024 slots). `vstore` mints a directory capability as a badged copy of its endpoint
  (rights `WRITE | GRANT`, badge `1 << 63 | run << 32 | counter`, which never collides with
  `svcmgr`'s small counters or an earlier run's) and transfers it in the reply. The copy can be
  passed on like any capability.
- **Capabilities.** A capability `svcmgr` grants (`uses=vstore`) names the volume root with write
  access and the identity of its run. `DERIVE` narrows it to a subdirectory and/or read-only; a
  derived capability keeps the identity it came from. Paths are parsed by `carv-vstore-core`,
  which refuses `.` and `..`, so no path leaves a capability's directory; removing, renaming or
  replacing the directory itself is refused too. **Revocation:** once a commit removes a
  directory or renames it away, every minted capability whose directory was at or below it
  is forgotten (with its staged transaction), so its badge is refused from then on rather than
  silently following whatever later takes that path.
- **Transactions** are staged in the service (at most 1 MiB of paths and data and 1024 changes
  each, 8 open at once; a transaction whose capability was revoked gives its place up) and
  applied to the newest head as one commit at `COMMIT`; a change outside a transaction commits
  at once. Only a writable capability may begin or commit one. Reads see the last commit and
  read only the chunks a range covers. An append is staged as data and applied to the file as
  it is at commit, so a concurrent append that committed first is kept.
- **Storage** is charged per principal: each commit's `new_bytes` after it lands. The commit is
  made with `Transaction::commit_within(room left)`, which counts its exact `new_bytes` before
  publishing and refuses (freeing what it wrote) if they do not fit, so no commit overshoots
  the limit and none that fits is refused. A refused commit first collects garbage (at most once
  a second) in case expired versions give room back. Charges are recomputed from
  the retained history whenever the volume is opened or collected, so nothing is persisted
  beside the format; if that recount fails, `vstore` does not start. Format v1 records no
  owner for a block, so once collection drops the commit that brought data in, that data is no
  longer anyone's charge; attributing it to the principal of a later commit would charge one
  user for another's data. The limit therefore bounds what a principal writes within the
  retention window, not everything it ever stored; exact ownership needs a format v2 change.
- **History through a capability.** `LOG` through a minted capability lists only commits newer
  than the volume's head when it was minted, so a grant never reveals what its path held
  before (a directory renamed away and replaced, say). `svcmgr`'s capabilities, which name the
  whole volume, see all retained history.
- **Startup and the disk.** `vstore` formats the disk only when its first and last MiB (and
  both superblock slots) are all zero, where every partition table and common filesystem
  header lives. It refuses to start, or to commit, without the time from `timed`, rather than
  stamping commits with 0. If `blkd` takes its buffer back, it attaches again and retries
  once. If a superblock write fails mid-commit the store is poisoned; `vstore` then ends, and
  `svcmgr` restarts it to reopen the volume.

## Alternatives considered

- **Handles keyed by the client's badge** (file-descriptor style) need no minting, but cannot be
  passed to another process, which the shell's `--grant` and `spawn(..., caps)` need (P6).
- **Registering identities over IPC** (`svcmgr` calls `vstore` before each start) would block
  `svcmgr` on `vstore` and lose every registration when `vstore` restarts; the shared table
  survives restarts and never blocks.
- **Putting the principal in the badge** fits a uid but not the program hash.
- **A kernel "who sent this" query** would need an ABI change and still not know program hashes,
  which only `svcmgr` computes.

## Consequences

- No kernel or `docs/abi.md` change; `svcmgr`, `carv-rt` and `vstore` carry the convention.
- Every minted capability keeps a slot of `vstore`'s CSpace for good (point 3), so one run mints
  at most 768. Every `DERIVE` mints afresh, because the badge also keys the capability's
  buffer and transaction: two callers deriving the same directory get separate sessions,
  while holders of one capability passed on share its session (a receiver that wants its own
  derives a copy). A capability a client sends anyway also keeps the slot it lands in. A capability-delete method
  (and a way to refuse incoming capabilities) would lift this (a future ABI ADR).
- In ABI v1, `DESTROY` on an endpoint needs only `WRITE`, so any holder of a directory
  capability could destroy `vstore`'s endpoint, as any client of any service can today. This
  predates `vstore`; fixing it is a kernel and ABI change of its own.
- Minted capabilities do not survive a `vstore` restart (the table of what they name lives in
  its memory); their badges are then refused, never mistaken for new ones. `svcmgr`-granted
  capabilities keep working across restarts.
- Provenance is as good as the badge: a capability passed to another program still writes with
  the identity it was minted for. Giving each spawned program its own identity is left to the
  spawner that knows its hash (the shell, P6), which will need a trusted path such as asking
  `svcmgr` to spawn.
- History reads beyond `LOG` (`read_at`, `undo`, snapshots) are served when the shell needs them
  (P6.6).
