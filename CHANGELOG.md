# Changelog

All notable changes to CarvOS are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow SemVer `0.y.z`.
Every PR adds a line under *Unreleased*; the release PR moves them under a version heading.

## [Unreleased]

### Changed
- `virtio-drivers` 0.13 → 0.14: `carv-virtio`'s HAL takes the new `access_platform` argument
  (ignored, since CarvOS programs no IOMMU) and states why `open` creates only one
  `PciTransport`, whose constructor is now `unsafe` (#199).

### Fixed
- The `process` smoke scenario waits two seconds before it types: `uptime` counts whole seconds, so
  a fast host could ask within the first one, get a correct 0 and fail the check (#106).
- CI: the docs gate exempts a Dependabot PR by its author instead of `github.actor`, so pressing
  "Update branch" on one no longer makes the gate fail (#196). Dependabot now ignores `zerocopy`
  0.8.64 and later until the next toolchain bump: it had widened the `<0.8.64` bound that keeps
  the pinned nightly building (#195).
- The boot-time LAPIC timer check no longer fails under a busy emulator. It counted timer
  interrupts in a 100 ms PIT wait and required 90–110, but QEMU's TCG drops periodic
  interrupts while the host deschedules the vCPU (43–88 were seen). The boot and the in-kernel
  test now check the timer registers against the HPET/PIT calibration and accept 1–110
  interrupts: a dead timer, a masked one or one running fast still fails.
  Calibration no longer trusts the wait it asked for: against the HPET it divides by the time
  that actually passed (retrying a sample if the CPU was away around the start or end of the APIC
  count, and keeping the PIT rate if eight tries find no clean one), and against
  the PIT it keeps the smallest of three measurements, since an overshooting wait only inflates
  the count and would program a slower timer.
- `cargo update -p serde_json`: bump serde_json 1.0.154 → 1.0.157 (and serde 1.0.230), clearing the
  RUSTSEC advisory and yanked `serde_core` 1.0.229 that failed `cargo deny check`.
- `cargo update -p rustix`: bump the transitive `rustix` 1.1.5 → 1.1.6 to pick up the fix for
  RUSTSEC-2026-0486 (unsound xattr functions), which failed `cargo audit --deny warnings` (#166).
- P3.1: `carv-rt` heap host tests no longer perform direct raw-pointer writes, which removes
  CodeQL's false-positive invalid-pointer alerts while preserving growth, reuse, alignment and
  allocation-failure coverage (#67).
- P3.1: `carv-rt` rustdoc no longer breaks the host-target `cargo doc` build — cross-references to the
  `target_os = "none"`-gated `runtime`, `sys` and `set_console_cap` items are plain code spans, not
  intra-doc links, so they resolve on both targets (#67).

### Added
- P7.4: `grant` (#108, ADR-0013) gives a user a directory outside their home for a while, if a rule in
  `/system/policy/rules` (`allow alice /system/policy write 10m`) allows it. `grant` alone lists
  what you may ask for. Members of `admin` can always ask for the policy itself and for the record
  of grants in `/system/grants`; no rule can allow the accounts. `vstore` refuses an expired
  capability and everything derived from it, and gains the request `EXTEND`. New smoke scenario
  `grant`; a rebooting scenario can now type on its second boot too.
- P7.3: user commands (#107, ADR-0012), as shell built-ins that ask `authd`.
  - `useradd NAME [GROUP…]` and `userdel NAME [-r]` for members of `admin`; `passwd [NAME]` and
    `groups [NAME]` for yourself, or for anyone if you are an admin; `logout`.
  - `authd` asks for passwords on the console itself, so no shell or program sees one.
  - `userdel` keeps the files as `/home/<name>.<uid>` unless `-r` is given.
  - `log` shows the user's name as the principal instead of the uid, through a capability that can
    only look up names.
  - A session's default CPU share is 1.5 ms per 10 ms (was 2 ms), so `authd` can hash passwords
    while it runs.
  - `cargo xtask smoke` gains the scenario `accounts`.
- P7.2: login (#106, ADR-0011).
  - `authd` asks for a name and a password on the console and starts `sh` for the user, on a budget
    with the user's own limits. The shell's `/` is the user's home directory; an admin's shell also
    gets `svc`. When it ends, `authd` asks again.
  - Five wrong passwords in a row lock a name for 60 seconds. Names without an account behave the
    same.
  - `whoami` shell built-in: name, uid and groups.
  - `vstore` request `DERIVE_FOR` and the `svcmgr.conf` flag `login`: a login service can derive a
    directory capability that acts for a user, so `log` names the user and `sh`'s hash.
  - `cargo xtask run --shell` now starts with the login (first boot asks for an admin password), and
    `cargo xtask smoke` gains the scenario `login`. `svcmgr`'s memory limit is 224 MiB (was 160).
- P7.1: `authd`, the user account service (#105, ADR-0010).
  - Each user is one record in `/system/users`: name, uid, groups, home, default budget and an
    Argon2id password hash. Uids are never reused.
  - On first boot it creates the user `admin` and `/home/admin` in one transaction. The password is
    typed twice on the console, without an echo. Test images carry it in an initrd file instead.
  - `cargo xtask smoke` gains the scenarios `users` and `setup`, and `--only NAME[,NAME…]` to
    repeat single scenarios.
- P6.7: the process coreutils (#97) as shell built-ins, since each acts with a capability the
  shell itself holds.
  - `caps` lists the shell's own capabilities as a table of `{slot, type, rights, name}`
    (rights as `rwgxdv` letters).
  - `ps` lists the services `svcmgr` supervises as `{name, run, state, cpu, memory, limit}`, and
    `kill <service>…` stops them (`svcmgr` restarts those that restart).
  - `date` gives the time as a `Time` value and `uptime` as a `Duration`, both from `timed`.
    `clear` clears the screen. `help` and `echo` were already there.
  - `svcmgr` serves the new endpoint `svc` itself, with a thread of its own (`svcmgr::control`:
    `LIST`, `KILL`). `uses=svc` may list the services. Only a service with the new `control`
    flag may stop them, told apart by the per-run badge on its capability.
  - `timed` answers the new `UPTIME`: seconds since it started, since the kernel has no clock a
    program can read.
  - The shell's `svcmgr.conf` line adds `uses=vstore,time,svc control`. The new `process` smoke
    scenario checks the `caps` table, `ps`, `date` against the host and `uptime`, then kills
    `timed` and sees it come back as run 2.
- P6.6: the history coreutils (#96) `log undo snapshot diff` (`userland/<name>`).
  - `log [path]` writes one `{commit, time, principal, program, kind, size, new_bytes}` record per commit that changed a path.
  - `undo <path> [--to <commit>|--before <time|10m>]` undoes the newest change, or puts the path back to a commit or time, as a new commit.
  - `snapshot [name] [-d]` lists, takes or deletes volume snapshots, from `/`.
  - `diff <path> [--to …|--before …]` writes `{op, line, text}` line changes (Myers, in `carv_fs::history`) or `{op, name, kind, size}` entry changes.
  - `vstore` gains the requests `READ_AT`, `STAT_AT`, `LIST_AT` (by commit ID, a time, or seconds ago), `RESTORE`, `UNDO` (staged like other changes; they revoke capabilities for directories they replace), `SNAPSHOT` and `SNAPSHOTS` (root capabilities with the whole history only, `Status::NotPermitted` otherwise).
  - A capability reaches only commits from the one newest when it was granted. The new `DERIVE` right `RIGHT_HISTORY` keeps the parent's reach, and the shell derives working-directory capabilities with it.
  - Snapshot-limit errors are now `TooLarge`, not `IoError`.
  - The `history` smoke scenario writes, overwrites 12 s later, runs `undo --before 6s`, reads the first version back and checks `log` shows 3 commits. Smoke input can now come in steps with pauses.
  - xtask builds programs as `name@version`, because crates.io's `log` shares the coreutil's name.
  - `carv-value`, `carv-fs` and `carv-rt` build at `opt-level = "s"` in dev, which roughly halves the shell's program archive. Every mapped page costs 16 KiB of budget. The shell's `memory=` is now 48M.
- P6.5: the file coreutils (#95) `ls cat mkdir rm cp mv stat touch write` (`userland/<name>`)
  and the shell built-ins `cd` and `pwd`. The working directory is a capability: the shell
  holds the `vstore` root (`uses=vstore`), keeps an absolute working directory, and grants a
  program whose schema asks for `vstore:read` (`ls cat stat`) a read-only capability for it, or
  for `vstore:write` a writable one, at `carv_fs::CWD_SLOT`; other programs get none. Program
  paths lead only downwards. `ls` and `stat` write `{name, kind, size, modified}` records for
  `where`/`sort-by`/`get`; `cat` writes text or bytes; `write [-a]` stores its input; `cp -r`
  and `rm -r` change a tree in one transaction; `mv` is one atomic rename; `mkdir -p`;
  `touch`. The new `crates/carv-fs` holds the shared path and flag handling and a `vstore`
  directory-capability client. `run --shell` and the shell smoke scenarios now boot `blkd`,
  `timed` and `vstore` too, and a new `files` smoke scenario builds a tree under `/home`, lists
  it with filters, copies, moves and removes. `svcmgr` gets 160 MiB (was 96 MiB) for the larger
  initrd, and `carv_initrd::build` allocates the archive once instead of growing it.
- P6.4: the shell's pipeline operators (#94), in `userland/sh/src/ops.rs`: `where <field> <op>
  <value>` (`== != < <= > >= =~`; sizes compare with `1.5MB`/`2KiB`, durations with `250ms`,
  times with `2026-12-18[T10:30:00]`), `get` (one field's values, or records of several),
  `select`, `sort-by <field> [-r]` (stable, a total order across kinds), `take`, `first`,
  `count`, `each <built-in> …`, `to-json [--compact]` and `from-json [<text>]`. Fields may be
  dotted paths (`owner.uid`) and `it` is the value itself; a table in the stream counts as its
  rows. `carv_value::json::from_json` reads strict RFC 8259 JSON (depth-limited, duplicate
  keys refused), and `to_json` writes whole floats with `.0` so they read back as floats.
  Golden files per operator in `userland/sh/tests/golden/`; the `shell` smoke scenario also
  runs `echo 5 3 9 | sort-by it -r | take 2 | to-json -c`.
- P6.3: `userland/sh`, the typed shell (#93), and `userland/echo`. `sh` takes raw console input
  and edits lines itself (backspace, `^U`, `^C`, up/down history); parses pipelines with quoted
  strings, numbers, flags, `--grant <name>` and a trailing `--json`; runs the built-ins `count`,
  `describe`, `help` and `history`; and starts programs from an archive `svcmgr` builds for it.
  Each stage gets only a pipeline capability, the console and the capabilities its `--grant`s
  name, and its arguments, input and output travel as `carv-value` CBOR over the new
  `carv_rt::pipe` protocol (`args`, `next`, `emit`). Results are rendered, or printed as JSON.
  `cons` gains a raw input mode and immediate writes (`carv_rt::console::{set_raw, read_raw,
  write_now}`). `svcmgr.conf` gains `programs=<file>,…` (an archive of those programs, plus a
  `.uses` manifest, mapped into the service) and `delegate` (its console and `uses=`
  capabilities come with `GRANT`). `carv_value::render` shows a string on its own as multi-line
  text. New `shell` smoke scenario and `cargo xtask run --shell`.
- P6.2: every ring-3 program embeds its command schema in an ELF `.carv_schema` section (#92).
  Each program's `build.rs` builds a `carv_value::schema::Schema` (new builders `Schema::new`,
  `with_arg`, `with_input`, `with_output`, `with_cap`, and `Arg::positional`, `switch`, `named`)
  and writes its CBOR encoding to `$OUT_DIR/carv_schema.cbor`; `carv_rt::entry!` embeds it, and
  `carv-rt/linker.ld` keeps it as a non-loaded section. `carv_elf::section` finds a named section
  without allocating. `carv_value::json` (`to_json`, `to_json_pretty`) writes any value as JSON
  and `carv_value::render::help` writes a command's help text. New `cargo xtask describe PROGRAM
  [--json] [--release]` prints a program's schema; `cargo xtask build` (and the initrd, after
  stripping) refuses a program whose schema is missing, does not decode or is not named after it.
- P6.1: `crates/carv-value` (#91), the shell's typed data model: a `Value` enum (null, bool,
  int, float, str, bytes, time, duration, size, path, capability reference, list, record,
  table), a strict deterministic CBOR codec (shortest heads, definite lengths, f64 floats
  with one canonical NaN, private tags `0x43415201`–`0x43415206` for the CARV kinds; the
  decoder rejects anything non-canonical, checks lengths before allocating and limits
  nesting to 64), schema types for command signatures (`Type`, `Arg`, `Schema`, encoded as
  values) and a plain-text table renderer with human units for sizes, durations and times.
  The codec is hand-written instead of `minicbor`, whose BlueOak-1.0.0 licence is not on
  the `cargo deny` allow list. Proptests round-trip every value and feed damaged input to
  the decoder; golden files pin the renderer's output.
- P5.6: `cargo xtask mkfs [--out PATH] [--size MIB] [--force]` (#89) formats a vstore volume
  in a host file with `carv-vstore-core` built for std (its new `std` feature adds
  `FileDevice`): mkfs, then one system commit creating `/system` and `/home`. It refuses to
  replace an existing file without `--force`. `image` (and every QEMU launch) now creates a
  missing `target/data.img` this way instead of blank, and leaves an existing one alone.
  `vstore` joins the default `svcmgr.conf` (CPU 500 µs, so the services still add up to 5 ms)
  and logs what `/` holds when it comes up; the `uefi` smoke scenario checks that it mounts the
  volume (`/ holds home, system`) rather than formatting the disk. Every smoke scenario now
  boots on a disk of its own in `target/smoke/` (a fresh volume, or blank for the rebooting
  ones), never the developer's `target/data.img`. 3 new xtask tests and a `FileDevice` test.
- P5.5: the `vstore` service (#88, ADR-0009). `services/vstore` keeps a format-v1 volume on the
  disk `blkd` serves (formatting a blank disk) and serves directory capabilities: badged copies
  of its endpoint, each naming a directory, whose paths only lead downwards. `DERIVE` mints a
  narrower one (a subdirectory, optionally read-only) that can be passed on. Changes commit at
  once or, between `BEGIN` and `COMMIT`, as one commit; `LOG` lists who and what changed a path.
  Every commit records the principal, budget and BLAKE3 of the program, which `vstore` reads
  from `svcmgr`'s new identity table by badge, and its new bytes are charged to the principal
  against its storage limit. `svcmgr` gains the `principal=`, `storage=` and `mint` settings,
  and `carv_rt::spawn::Spec::own_cspace` gives a minting server a capability to its own
  CSpace. `carv-vstore-core` gains `Store::read_range` (reads only the chunks a range covers)
  and `Transaction::append_file`; `Store::log_page` skips without keeping what it skips and can
  stop at a time; `Transaction::commit_within` refuses a commit larger than a limit before
  publishing it (`Error::OverLimit`); `Store::poisoned` reports a failed publish. 20 host tests
  for the service; the new `vstore` smoke scenario runs
  `userland/vstorecheck` as user 1000 on two boots and checks the logged program hash against
  `svcmgr`'s, a read-only refusal, the storage limit and that the commit survives the reboot.
- P5.4: history API for `carv-vstore-core` (#87). `Store::commit` resolves a retained commit by
  ID; `log(path, limit)` lists the commits that changed a path with their provenance;
  `read_at`, `stat_at` and `list_at` read any retained commit; `commit_before(time)` finds the
  state at a time; `undo(path)` and `Transaction::restore(path, commit)` put a file, a directory
  tree or the whole volume back as a new forward commit, sharing the old objects. Snapshots
  (`snapshot`, `delete_snapshot`) and the retention policy (`set_retention`) are superblock-only
  `Refs` updates, and `gc(now)` keeps the head, the snapshots, every commit younger than
  `keep_all_secs` and the newest commit of each UTC day within `keep_daily_secs`, grafts the
  kept commits over the dropped ones and recomputes free space from the new reachable set. Ordinary
  writes keep out of a contiguous 16-block reserve that only GC, snapshot deletes and policy changes may use, so a
  full volume can still be given a shorter policy and collected; GC keeps `Refs` within one object
  with room for all 64 snapshot entries at their largest, giving up as few of the oldest kept commits
  (daily tier first) as it must, and a volume holds at most 64 snapshots (format §9, §12;
  ADR-0008 records these writer rules, the encoding and version 1 are unchanged). 29 host
  tests, among them a proptest that overwrites every free block after random commits, undos,
  snapshots and GCs and then reads back every retained commit, and a crash at every point of a
  GC.
- P5.3: crash consistency for `carv-vstore-core` (#86). `crash::CrashDevice` loses power after a
  chosen number of writes and flushes; the image a reboot finds keeps every flushed write plus
  any subset of the unflushed ones, in any order and torn by sector, and each flush applies its
  writes durably in a random order (reads always see the latest write). A proptest (random
  workloads with aborts, crash points spread over each workload's own length, several images)
  and crashes at every point of two fixed workloads, one of them reusing freed blocks after the
  allocator wraps, check that open gives the last acknowledged version (head commit, paths,
  contents and mtimes) or the commit whose superblock was in flight, never needs the degraded
  fallback, keeps every acknowledged version in its parent chain with all their files readable,
  and still takes commits.
- P5.2: `carv-vstore-core`, the versioned object store's pure core (#85). It implements
  `docs/vstore-format.md` v1 over a `BlockDevice` trait (`RamDevice` for tests and host tools):
  strict canonical codecs for pointers, blobs, chunk lists, trees, commits, refs and superblocks;
  `mkfs`; `open` with A/B superblock selection and fallback; a reachability walk that rebuilds the
  free map and the dedup index; next-fit allocation; and transactions (write, read, list, stat,
  mkdir, remove, rename) committed through the superblocks. Released blocks stay in use until a
  flush drains their writes; a transaction reclaims what it overwrote before reporting no space;
  a blob found by dedup is verified before it is shared; a superblock in the wrong slot is
  ignored, and open falls back to the older slot when the newer state's walk finds corruption
  (including chunk lists that don't add up to their file size) and erases the rejected one. Open and mkfs flush the device first;
  ranges are reserved before they are written; lists and trees deduplicate only when their
  stored bytes match, so a repaired chunk reaches new chunk lists. Rename's depth check reads a
  shared subtree once.
  The spec's default retention is now every commit for 7 days, then one per day until 90 days
  (was: daily forever), walks deduplicate by pointer rather than by ID, and a crash during the
  final superblock flush may open either the old or the new state.
- P5.1: `docs/vstore-format.md`, the versioned object store's on-disk format v1, and ADR-0007
  (proposed) (#84). Copy-on-write objects (64 KiB blobs, chunk lists, trees, commits with
  provenance, refs) on 4 KiB blocks; BLAKE3 IDs over content with locations carried in 48-byte
  pointers; A/B superblocks; free space derived from reachability instead of an on-disk map; GC by
  retention policy and history grafts; test vectors for the IDs.
- P4.4: `timed`, the wall-clock time service, and `date` (#82). New pure crate `carv-rtc` reads
  the CMOS real-time clock consistently (waits out updates, rereads until two reads agree),
  decodes BCD/binary and 12/24-hour registers and converts dates to and from Unix time. `timed`
  gets ports 0x70–0x71 (`svcmgr.conf`: `ports=0x70:2 serves=time`), reads the clock afresh for
  every `NOW` request and runs in every image. `userland/date` prints
  `date: YYYY-MM-DD HH:MM:SS UTC (unix N)`; the new `date` smoke scenario checks that it is
  within a minute of the host's clock.
- P4.3: `randd`, the random number service (#81). It drives virtio-rng through `carv-virtio`
  (`svcmgr.conf`: `pci=1af4:1044 serves=rand`) and answers `GET` requests of up to 48 bytes
  straight from the device (protocol in `services/randd/src/lib.rs`). It runs in every image;
  QEMU gets a `virtio-rng-pci` device fed from the host's `/dev/urandom`. New
  `userland/randcheck` reads 1 KiB and prints a summary; the new `rand` smoke scenario boots
  twice and checks that each sample looks random and that the two differ. Both print through
  `cons`, like the other drivers.
- P4.2: `netd`, driver half — virtio-net receive and transmit (#80). `netd` opens the card
  through `carv-virtio` (`svcmgr.conf`: `pci=1af4:1041`), reports its MAC, sends an ARP request
  for QEMU's gateway 10.0.2.2 until it answers, logs received frames and answers ARP requests for
  its static address 10.0.2.15 (pure Ethernet/ARP parsing in `services/netd/src/lib.rs`). It runs
  in every image; the UEFI smoke scenario checks that the gateway's ARP reply arrives. Dev builds
  compile `netd` at `opt-level = 2`, like `blake3`: unoptimized, the generic virtio-net driver
  overflows a service's 16 KiB stack. `blkd`, `netd` and `blkcheck` now print through `cons`
  (`console` in `svcmgr.conf`), which writes whole lines: printing byte by byte through the
  kernel, several services starting at once garbled each other's lines.
- P4.1: `blkd`, the virtio-blk block device service (#79). ADR-0006 (proposed) adds, without
  changing anything already assigned, a `PciDevice` object type (12) and `invoke` methods 18–25:
  `PCI_DEVICE_GET` on IRQ control (bridges refused, one object per function, BARs sized once),
  `PCI_CONFIG_READ`/`PCI_CONFIG_WRITE` (BARs and identity registers are not writable),
  `PCI_BAR_INFO`, `PCI_BAR_MAP` (uncached, tagged as device memory), `PCI_DMA_MAP` (physically
  contiguous frames; the device's bus mastering is turned off before they are freed),
  `FRAME_MAP` (reference-counted shared frames) and `ADDRESS_SPACE_UNMAP`. New pure crate
  `carv-pci` (BAR decoding and emulation), `carv-frames` contiguous allocation, and
  `carv-virtio`, the `virtio-drivers` 0.13 HAL for user-space drivers (bounce-buffered DMA,
  polling). `svcmgr.conf` gains `pci=`, `serves=` and `uses=`; `blkd` serves `blk` (INFO, ATTACH a
  shared 4 KiB buffer, READ, WRITE, FLUSH) and runs in every image. New `userland/blkcheck` and a
  `blk` smoke scenario that writes a pattern, reboots on the same fresh disk and reads it back
  (`xtask` scenarios can now boot twice). QEMU's virtio devices are attached modern-only
  (`disable-legacy=on`). `zerocopy` is held below 0.8.64 and `thiserror` at 2.0.18 until the next
  toolchain bump (newer zerocopy needs `allocator_api` on the pinned nightly; newer thiserror pulls
  a second `syn`).
- P3.4: the `cons` console service (#70). ADR-0005 (proposed) adds, without changing anything
  already assigned, an `IoPort` object type (11) with `invoke` methods 15–17 (`IO_PORT_GET` on IRQ
  control, `IO_PORT_IN`, `IO_PORT_OUT`; ports the kernel drives are refused and a port belongs to
  one object at a time) and makes `CSPACE_COPY`'s `a3` the copy's badge (`carv-caps`
  `transfer_badged`). `services/cons` drives COM1: it buffers each client's output by badge and
  writes it a whole line at a time, and runs serial input through a line discipline (echo,
  backspace, ^U) that clients read with `carv_rt::console::read_line`. `svcmgr.conf` gains
  `binary=`, `arg=`, `restart=no`, `ports=`, `irq=`, `console` and `console-server`; `svcmgr` gives
  each console client its own badged endpoint copy and hands out device capabilities from the IRQ
  control `init` now grants it. `carv-rt::spawn` grants name the child slot and badge. New
  `userland/chatter` and a `console` smoke scenario (two clients at once plus a typed line; `xtask`
  scenarios can now type on the serial console and check the whole log)). Console input treats CR LF as one line end, a line part-way read belongs to its reader, and
  `svcmgr` gives each console client run a fresh badge and frees device capabilities it could not use.
- P3.3: `spawn` and `svcmgr` (#69). ADR-0004 (proposed) adds, without changing anything already
  assigned, a `CSpace` object type and `invoke` methods 9–14 (`ADDRESS_SPACE_WRITE`, `CSPACE_COPY`,
  `THREAD_BIND_CSPACE`, `THREAD_BIND_EXIT`, `THREAD_READ`, `BUDGET_RECLAIM`), and has the kernel map
  a read-only copy of a `boot/initrd` module into `init` at `0x2000_0000`. `carv-rt::spawn` starts
  an ELF image as a new process with its own child budget, address space and CSpace, holding only
  the capabilities the parent grants, and reclaims it through its budget; `carv-rt::slots` hands out
  CSpace slots. New crates: `carv-elf` (the kernel's ELF validator, now shared and host-tested) and
  `carv-initrd` (a flat archive with a BLAKE3 hash per file). New services: `services/svcmgr`
  (reads `svcmgr.conf` from the initrd, checks and logs each binary's BLAKE3, starts each service,
  restarts it up to three times when its thread ends) and a stand-in `services/cons` (the console
  itself is P3.4). `init` starts `svcmgr`. `cargo xtask` builds the services, packs
  `target/initrd` into every image as `boot():/boot/initrd`, and gains a `restart` smoke scenario
  that kills `cons` once and checks that `svcmgr` restarts it. `BUDGET_RECLAIM` walks a budget's subtree without recursion and stops
  every thread in it before destroying anything; `svcmgr` keeps 1 ms per period for itself (services
  share the other 5 ms) and does not restart a service whose last run could not be reclaimed.
- P3.2: `carv-rt::ipc`, the IPC helper layer (#68): the `Wire` trait for typed request/response
  messages, a `Client` over a `Channel`, a `serve` loop (and `server!` macro) over an `Endpoint` using
  `recv`/`reply_recv`, `ERROR_LABEL` replies for undecodable requests, and kernel-syscall transports;
  host tests run an echo service and client over a loopback transport.
- P3.1: `carv-rt`, the user-space runtime (#67): `entry!` defining `_start`, one wrapper per syscall and
  `invoke` method, a global allocator whose heap grows by mapping frames from the program's budget
  (`ADDRESS_SPACE_MAP`; allocation fails cleanly when the budget is used up), a panic handler that prints
  and exits the thread, and `print!`/`println!` over `debug_putc` or a console capability (provisional
  `WRITE` message encoding for the P3.4 `cons` service). Pure parts (heap growth, console encoding,
  status decoding, spin lock) have host tests. New `userland/hello` hello-world program, built by
  `cargo xtask build` and booted as the root task by a new `hello` smoke scenario (eight scenarios now);
  `userland/init` is rebuilt on `carv-rt` and the shared user linker script moved to
  `crates/carv-rt/linker.ld`. CI `build` also runs clippy on the user-space crates.
- LAPIC timer calibration now uses the ACPI-discovered HPET main counter, retains the PIT as a
  fallback and independent reference, and checks both measurements agree within 5% (#126).
- Phase 2 signed off (#55): ADR-0003 (ABI v1 addendum) accepted by the maintainer; `docs/PLAN.md`
  §11 marks P2 done.
- P2.4–P2.9 completed (#59–#64): kernel objects with state in one registry behind `invoke`
  (`BUDGET_CREATE`/`DESTROY` for every type, child budgets carved out with `carv-budget`); the
  kernel heap charges its own Budget on every allocation; `syscall` entry with per-thread kernel
  stacks (guard pages), `sysretq`/`iretq`, context switch and EFER.SCE; a preemptive budgeted
  round-robin scheduler (30/70 test measures 31/69); blocking IPC send/recv/call/reply_recv on the
  `carv_abi::Message` layout with ping-pong latency printed; I/O APIC driver with `IrqControl`/`Irq`
  capabilities routing GSIs to Notifications; `userland/init`, built by `cargo xtask build` and
  loaded from a Limine module, runs in ring 3 with its root CSpace. Smoke and perf now wait for
  `init: idle` instead of `halting`. ABI v1 addendum (syscall results, `invoke` methods, root
  CSpace, `debug_putc` in all builds) accepted in ADR-0003. 42 in-kernel tests. Review fixes
  preserve per-thread x87/SSE state, enforce transfer GRANT on attached capabilities, reject
  unsupported level-triggered IRQs, and account for page-table frames, the idle stack, and ELF
  mappings before use.
- P2.9: in-kernel tests for `kernel/src/elf.rs` (#64): a valid image is accepted and non-load
  headers skipped; truncated, non-x86-64 and out-of-bounds program-header tables, W+X, overrun,
  wrapping, misaligned and overlapping segments, an entry point outside an executable segment and
  too many segments are rejected; `map_into` maps page-rounded ranges, copies exact file bytes and
  reports mapper failures. The completed loader now starts `userland/init` at boot.
- P2.1: added the `carv-abi` crate with syscall numbers, IPC message layout, error codes, and
  capability-rights bits, documented in `docs/abi.md`.
- P2.2: `carv-caps`, a pure `no_std` capability-space library with fixed slots, attenuating copy and
  badge minting, derivation tracking, descendant revocation, and proptest coverage.
- P2.3: `carv-budget`, a pure host-testable `no_std` crate for CPU period refills, memory charges,
  hierarchical child-limit carve-outs, and rate-limited token buckets.
- `nightly.yml`: a `report-status` job (`issues: write` only, `needs: [nightly, publish]`,
  `if: always()`) creates or updates a single pinned "Nightly is failing" issue with a link to the
  run when nightly fails, and closes it with a comment the next time nightly is green (PLAN.md
  §7.4).
- P1.7: PCI(e) enumeration — `platform::pci` walks every MCFG ECAM region (bus 0 plus the secondary buses of
  PCI-to-PCI bridges inside the region's bus range), reading each candidate's header through a single scratch
  mapping (no permanent config-space mappings), and records vendor/device/class and the config page's physical
  address per function; virtio devices are named (blk, net, rng, console, 9p). Boot prints
  the list, the UEFI/BIOS smoke scenarios expect `virtio-blk` and `virtio-net`, and an in-kernel test requires
  the q35 host bridge and both virtio devices with matching class codes.
- P1.6: ACPI tables — `platform::acpi` parses the RSDP Limine hands over with the `acpi` crate (5.x, `alloc`),
  reaching tables through the HHDM (a region with pages the direct map skips is mapped whole, read-only and
  cached, into a small window via the new `paging::map_reserved`), and keeps a
  `Summary`: table signatures, MADT local-APIC address, CPU APIC ids and I/O APICs, HPET base, and MCFG ECAM
  regions for P1.7. Boot prints all of it; the UEFI/BIOS smoke scenarios expect the HPET line; an in-kernel test
  checks the MADT, matches the boot CPU's APIC id against the running local APIC, and requires HPET and MCFG.
- P1.5: local APIC + timer — the legacy 8259 PICs are remapped and masked (`arch::x86_64::pic`), the xAPIC register page is
  mapped uncached at `paging::KERNEL_MMIO_BASE` (new `paging::map_mmio`; Limine's direct map does not cover device
  memory) and enabled (`arch::x86_64::apic`), its timer is calibrated against PIT channel 2
  (`arch::x86_64::pit::busy_wait_ms`) and runs periodic at 1 kHz on vector 32 with a spurious-vector handler;
  the PICs' 16 vectors (`0xE0..=0xEF`) get no-op handlers so a spurious IRQ7/IRQ15 is swallowed; boot enables
  interrupts, requires 90–110 ticks over a PIT-timed 100 ms (panics otherwise) and prints the success line the
  UEFI/BIOS smoke scenarios expect;
  an in-kernel test counts 100 ± 10 ticks over a PIT-timed 100 ms wait.
- P1.4: kernel heap — `kernel::mm::heap` maps 1 MiB of fresh frames at `KERNEL_DYNAMIC_BASE + 256 MiB` and
  installs `linked_list_allocator` (no default features) as the `#[global_allocator]` behind the kernel spin lock
  with interrupts off; `alloc` is enabled in `chisel`; boot prints the heap layout; in-kernel tests exercise
  `Vec`/`Box`/`BTreeMap` and prove memory returns to baseline after 200 allocate/free rounds. Bytes in use are
  charged to the kernel heap's Budget. An explicit `#[alloc_error_handler]` reports
  `kernel heap exhausted` with the request and heap state and takes the panic path; the `oom` smoke scenario
  (`oom-test` on the cmdline) proves it.

### Fixed
- Fixed broken intra-doc links in the ABI and syscall documentation so strict rustdoc builds pass.
- `THREAD_START` now runs the thread in the starter's CSpace, as `docs/abi.md` specifies, rather
  than the creator's CSpace.
- Child-budget reservations are released through the specific child budget exactly once.
- Failed ELF loads return the charge for pages that were not mapped.
- The I/O APIC applies polarity and trigger modes only from explicit MADT overrides, so an identity
  default cannot overwrite an override.
- #141: IPC capability transfer now needs `GRANT` and installs the receiver's copy as a child of
  the sender's capability in a cross-CSpace derivation tree (`carv_caps::CapSpaces`), so revoke
  removes it.
- `carv-caps` reclaims derivation nodes (#142): deleting a capability splices its node out of the
  tree and hands its children to its parent (so revoking an ancestor still reaches them), revoked
  nodes are freed, and freed nodes are reused. A CSpace never holds more nodes than slots
  (`CSpace::node_count`, storage reserved in `CSpace::new`); first-child/next-sibling links and a
  preallocated traversal stack prevent allocations during derivation and revocation. `revoke` clears
  slots through a node-to-slot link instead of scanning every slot per descendant. Tests: 10 000
  copy/delete cycles and a 10 000-link deleted chain stay bounded, broad revocation uses reserved
  storage, and a proptest checks revocation through deleted links against a model.
- P2.6 (#61): the scheduler model keeps each thread's CPU allowance in a `carv_budget::Budget`
  instead of its own copy of the refill math (the kernel now depends on `carv-budget`);
  `Thread::new` returns the budget error for a zero period or an allowance above its period, and
  `Thread::with_budget` accepts a carved-out budget. A new in-kernel test checks 20%/50% threads
  are throttled once their allowances are spent and refilled on the period boundary.
- P2.5 (#140): the GDT now places user data 8 bytes below user code, so `sysretq` loads SS from the
  user data descriptor instead of the upper half of the TSS descriptor; STAR is programmed with
  `Star::write`, which panics at boot on an incompatible layout, and an in-kernel test checks that
  STAR decodes back to the GDT selectors. LSTAR and SFMASK use the crate's typed writers too, which
  removes the `unsafe` block from `syscall::init`.
- P2.6: correct the scheduler kernel test to account for the initial dispatch not charging a thread;
  verify round-robin skips it only after its budget is exhausted; charge each quantum before
  advancing time so a boundary quantum is not deducted from the next period.
- `cargo xtask image` pins the ISO's volume id (`CARVOS`), application id (`CarvOS`) and preparer id: without
  them xorriso writes its own version string into the volume descriptors, the one remaining difference (16 bytes)
  between a Fedora build and the runner's `v0.1.1-rc.1` image (kernel ELF and every file were already identical).
- P1.6: migrate ACPI table parsing to `acpi` 6.1.1, including the expanded `Handler` contract,
  revised table iteration and platform/MCFG APIs.
- ACPI MADT existence assertion in `kernel/src/test.rs` now prints the parsed table names
  (`s.tables`) instead of a table count, so a missing-MADT failure shows which tables were actually
  parsed (20bcd7d, #100).

### Changed
- README, PLAN, changelog and the `carv-abi` API docs now consistently describe the completed
  Phase 2 implementation, the minimal ring-3 `init`, the 42 kernel tests, the Phase 3 project
  status, and which security/nightly work remains planned.
- P2.7: the kernel now depends on `carv-abi` and takes its IPC message limits from it
  (`MESSAGE_WORDS` = 6 inline words, `MESSAGE_CAPS` = 4 capabilities) instead of its own 4-word
  constant, so the kernel queues accept exactly what the frozen ABI v1 allows; an in-kernel test
  checks the limits. Conversion to the `repr(C)` wire `Message` happens with the syscall glue.
- Docs now match the tree: `userland/init` is implemented while services, `carv-rt`, the shell and
  coreutils remain planned; `cargo xtask gdb` is not implemented; the kernel heap charges its own
  Budget.
- Kernel doc-comment cleanup, no behaviour change: `force_stack_overflow`'s doc comment (which had
  been misattached to `force_oom`) now sits on the right function; the module doc no longer opens
  with the stale "P1.1 state" wording and now describes the actual order (banner right after
  serial init, interrupts enabled and the LAPIC timer validated just before halting); the
  guard-page comment in `force_stack_overflow` is worded in terms of `base` instead of a
  nonexistent `TEST_STACK_BASE` constant; the `RSDP` request static moved up next to the other
  Limine requests for readability; and the `interrupts_are_disabled_at_boot` test comment now says
  interrupts stay disabled for the whole test run (a test build's `test::runner` exits QEMU
  directly and never reaches `kmain`'s later `enable_interrupts()` call), instead of claiming there
  is no IDT yet.
- `release.yml` retries `cosign sign-blob` up to four times with backoff on transient Sigstore network errors
  (the `v0.1.1-rc.2` publish job needed a manual re-run) (#76).

## [0.1.1] - 2026-09-27

Phase 1 under way: the kernel now has a GDT/TSS/IDT with a handler for every exception, a physical
frame allocator and a page-table mapper, and releases are byte-identical on any machine. Also the
review follow-ups and fixes from the first day of public development.

### Changed
- The Claude Code settings file (`.claude/settings.json`, a Stop hook running the docs gate) is no longer
  committed and `.claude/` is gitignored: a shared hook file runs shell commands on every contributor's machine.
  Documentation-with-code is enforced by the `docs` CI check alone; a local hook is an optional personal setting.
- Review follow-ups (threads on #7, #24, #25, #30, #32, #33, #37, #39): the docs gate runs from the base
  branch's `xtask`, checks that `## [Unreleased]` actually gained content, requires a *new* ADR for
  `docs/abi.md`, and only honours a skip marker with a ≥ 20-character reason; `cargo deny` treats duplicate
  dependency versions as errors; the nightly workflow has a concurrency group; SBOMs are included in the
  release provenance subjects; `release-check` output writing is a tested helper; TOML quote stripping only
  removes a matching delimiter pair; the IDT also covers `#CP`, `#HV` and `#VC`; the frame allocator
  tracks *allocated* frames separately so a stray `free` cannot release a reservation, initialises only its
  own storage, and takes its lock with interrupts disabled; the mapper rejects pages outside the kernel
  dynamic region, returns the frame on failure, and also locks with interrupts disabled.
- `stack-overflow-test` passes `depth = 0` in `rdi` explicitly instead of relying on a leftover register value (#40).
- Review round 2 on the follow-up PR: the docs workflow bootstraps when the base `xtask` predates `--repo`; the
  skip directive must start a line and be followed by a separator; `mark_used_range` refuses ranges containing
  allocated frames; `Frame` constructors are crate-private and `paging::map` refuses frames the allocator has
  not handed out (`FrameNotOwned`).
- Release and nightly workflows split into a read-only build job and a minimal-permission publish job; the SLSA
  provenance is now also published as `carv-os-<tag>.intoto.jsonl` and `carv-os-<tag>.provenance.sigstore.json`
  release assets (#35). Fuller `.gitignore`; `CONTRIBUTING.md` added (#34, #35).
- Reproducible builds across machines (#29): the release profile enables cargo's `trim-paths = "all"`, so no
  checkout, registry or sysroot path reaches the kernel ELF, and `cargo xtask image --release` strips debuginfo
  from the ISO's kernel copy with the toolchain's `llvm-objcopy`. The release workflow's second pass now builds
  from a different directory with a fresh `CARGO_HOME` and requires identical ISO and kernel hashes.
- Release workflow: the build job declares its read-only `contents: read` token explicitly (#35).

### Added
- P3.1: `carv-rt`, the user-space runtime (#67): `entry!` defining `_start`, one wrapper per syscall and
  `invoke` method, a global allocator whose heap grows by mapping frames from the program's budget
  (`ADDRESS_SPACE_MAP`; allocation fails cleanly when the budget is used up), a panic handler that prints
  and exits the thread, and `print!`/`println!` over `debug_putc` or a console capability (provisional
  `WRITE` message encoding for the P3.4 `cons` service). Pure parts (heap growth, console encoding,
  status decoding, spin lock) have host tests. New `userland/hello` hello-world program, built by
  `cargo xtask build` and booted as the root task by a new `hello` smoke scenario (eight scenarios now);
  `userland/init` is rebuilt on `carv-rt` and the shared user linker script moved to
  `crates/carv-rt/linker.ld`. CI `build` also runs clippy on the user-space crates.
- P1.3: paging — `kernel::mm::paging` adopts Limine's page tables through the HHDM (`OffsetPageTable`) with
  `map`/`unmap`/`translate` and a kernel dynamic region at `0xffff9000_00000000`; in-kernel test maps, writes,
  reads back through the HHDM alias, translates and unmaps; new smoke scenarios `pfault` (unmapped access is
  reported by the `#PF` handler) and `sovflw` (recursion on a guard-paged stack ends in the double-fault
  handler — the test deferred from P1.1).
- P1.2: physical frame allocator — `crates/carv-frames` (pure bitmap allocator, 5 host tests) and
  `kernel::mm::frame` (bitmap carved from the first usable Limine region via the HHDM; frame 0 never handed
  out); boot prints free/total frames; in-kernel test allocates and frees 10 000 frames.
- P1.1: GDT with kernel code/data/TSS descriptors, a dedicated double-fault IST stack, and an IDT with a handler
  for every CPU exception (`#BP` resumes and is counted; `#DF` prints on its own stack and halts; everything
  else panics with the frame). `x86_64` 0.15 crate. Kernel cmdline `double-fault-test` and a `dfault` smoke
  scenario prove the double-fault path; in-kernel tests cover `int3` and the loaded selectors.

### Fixed
- In-kernel paging tests return their frame to the allocator before panicking when a `map` unexpectedly fails,
  matching the ownership discipline used everywhere else (#43).
- `carv-frames::free_range` guards its scan-hint update against out-of-range starts explicitly (the hint could
  never actually move past the bitmap; a test now proves the out-of-range case is harmless) (#38).
- `release-check` fails instead of silently continuing when `GITHUB_OUTPUT` cannot be written, and the release
  workflow refuses to publish without an explicit prerelease decision (#26); `[workspace.package]` parsing
  tolerates TOML comments (#27); the nightly stress loop checks `cargo xtask smoke`'s exit code rather than
  grepping one line (#28).
- `release-check`'s TOML comment stripping respects quoted strings (#31).

## [0.1.0] - 2026-09-27

Phase 0 complete: CarvOS boots under Limine on UEFI and BIOS, brings up a serial console, runs its
in-kernel tests, and ships through a reproducible, signed, attested release pipeline.

### Added
- P3.1: `carv-rt`, the user-space runtime (#67): `entry!` defining `_start`, one wrapper per syscall and
  `invoke` method, a global allocator whose heap grows by mapping frames from the program's budget
  (`ADDRESS_SPACE_MAP`; allocation fails cleanly when the budget is used up), a panic handler that prints
  and exits the thread, and `print!`/`println!` over `debug_putc` or a console capability (provisional
  `WRITE` message encoding for the P3.4 `cons` service). Pure parts (heap growth, console encoding,
  status decoding, spin lock) have host tests. New `userland/hello` hello-world program, built by
  `cargo xtask build` and booted as the root task by a new `hello` smoke scenario (eight scenarios now);
  `userland/init` is rebuilt on `carv-rt` and the shared user linker script moved to
  `crates/carv-rt/linker.ld`. CI `build` also runs clippy on the user-space crates.
- P0.1: Cargo workspace, pinned nightly toolchain, higher-half `chisel` kernel link, `cargo xtask build`.
- P0.2: Limine boot (v11.4.1, every file SHA-256 pinned), `cargo xtask image` (UEFI + BIOS bootable ISO
  plus a blank virtio data disk), `cargo xtask run` (QEMU with OVMF, KVM auto-detect, `--bios`,
  `--debug`, `--timeout`). The kernel prints the Limine handoff details over serial and halts.
- P0.3: 16550 serial driver on COM1 with loopback self-test, `kprint!`/`kprintln!`, a panic handler that
  reports file:line and message over serial, `SpinLock`, port I/O primitives, and
  `cargo xtask run --cmdline STR` (Limine passes it to the kernel; `panic-test` triggers a test panic).
- Repository infrastructure (P0.5/P0.6 partial): README with build, test and install instructions; CI
  workflow (`lint`, `host-tests`, `boot-smoke`, `docs-gate`, `image`, `all-green` gate) with SHA-pinned
  actions and least-privilege permissions; `cargo deny` policy; Dependabot for crates and actions;
  CODEOWNERS, PR and issue templates; `SECURITY.md`.
- `cargo xtask smoke` (UEFI, BIOS and panic boot scenarios with serial-output checks) and
  `cargo xtask docs-gate` (code changes must carry documentation), the latter also wired as a Claude
  Code Stop hook in `.claude/settings.json`.
- Licensed under MIT (`LICENSE`; `license = "MIT"` on every workspace crate, checked by `cargo deny`).
- CI split into one workflow per README badge: Build, CI (boot smoke), Security (cargo-deny, cargo-audit weekly,
  documented-unsafe lint, action-pinning check), Docs (docs gate, rustdoc, link check), Performance
  (`cargo xtask perf`: kernel/ISO size and boot-time budgets), CodeQL (Rust + Actions), OpenSSF Scorecard.
  Crate roots now `#![deny(clippy::undocumented_unsafe_blocks)]` and `#![deny(missing_docs)]`. Repo now public
  with secret scanning + push protection, private vulnerability reporting and Dependabot security updates on.
- P0.4: in-kernel test framework (`kernel/src/test.rs`: `#[test_case]` runner, `isa-debug-exit` pass/fail codes)
  and `cargo xtask test` — host unit tests, the test kernel booted in QEMU, and the boot smoke scenarios in one
  command; CI's `boot-smoke` job now runs it. Host-side `cargo test`/`clippy` use `--workspace --exclude chisel`.
- xtask: cargo's JSON messages are parsed with `serde_json` (paths with quotes or backslashes now survive; #13, #14);
  xorriso and `limine bios-install` output is shown on failure and with `CARV_XTASK_VERBOSE=1` (#15).
- xtask: failed-tool errors separate captured stdout and stderr with a newline (#18); README pre-PR checklist
  lists every required command including `cargo xtask test` and `cargo audit` (#19).
- xtask: captured tool stdout/stderr are trimmed consistently before being joined, so error output never has a
  blank line between them (#22).
- P0.8: release pipeline — `release.yml` (tag `v*` → `release-check`, reproducible ISO built twice and
  compared, full test suite, boot of the exact release ISO, `SHA256SUMS`, CycloneDX SBOM, Sigstore keyless
  signature, SLSA build provenance, GitHub pre-release with generated notes), `nightly.yml` (daily full tests,
  10-boot stress, 10-run perf, `cargo audit`, newest-nightly toolchain drift, rolling `nightly` pre-release),
  `cargo xtask release-check`, `run`/`smoke --iso PATH`, `SOURCE_DATE_EPOCH`-pinned ISO timestamps.
