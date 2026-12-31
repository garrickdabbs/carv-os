# CarvOS

[![Build](https://github.com/garrickdabbs/carv-os/actions/workflows/build.yml/badge.svg?branch=main)](https://github.com/garrickdabbs/carv-os/actions/workflows/build.yml)
[![CI](https://github.com/garrickdabbs/carv-os/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/garrickdabbs/carv-os/actions/workflows/ci.yml)
[![Security](https://github.com/garrickdabbs/carv-os/actions/workflows/security.yml/badge.svg?branch=main)](https://github.com/garrickdabbs/carv-os/actions/workflows/security.yml)
[![Docs](https://github.com/garrickdabbs/carv-os/actions/workflows/docs.yml/badge.svg?branch=main)](https://github.com/garrickdabbs/carv-os/actions/workflows/docs.yml)
[![Performance](https://github.com/garrickdabbs/carv-os/actions/workflows/perf.yml/badge.svg?branch=main)](https://github.com/garrickdabbs/carv-os/actions/workflows/perf.yml)
[![CodeQL](https://github.com/garrickdabbs/carv-os/actions/workflows/codeql.yml/badge.svg?branch=main)](https://github.com/garrickdabbs/carv-os/security/code-scanning)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/garrickdabbs/carv-os/badge)](https://scorecard.dev/viewer/?uri=github.com/garrickdabbs/carv-os)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

**CARV: Capability Authority & Resource Versioning.** A hobby operating system, written from scratch
in Rust for x86_64, that treats four things Linux, Unix and Windows bolt on afterwards as parts of
the base design:

| Pillar | What it means in CarvOS |
|---|---|
| **Capability authority** | A program starts with *no* access and can use only the handles it is explicitly given. No ambient authority, no all-powerful root. |
| **Versioned storage** | Every write is a transaction in a content-addressed history that records *who* and *which program* made it. Any change can be undone. |
| **Typed data** | Programs and shell pipelines exchange schema-described records, not text to be re-parsed. |
| **Resource budgets** | CPU, memory, network, storage and an energy estimate are always charged to a budget; every process runs against one. |

The kernel is a capability microkernel called **chisel**. The full design and phased roadmap live in
[`docs/PLAN.md`](docs/PLAN.md). This is a learning project — see [Status](#status) before expecting
anything to work.

> **Naming:** *CARV* is the design, *CarvOS* is the product, `carv-os` is this repository and its
> artifacts, `carv` prefixes crates and identifiers (`carv-abi`, `.carv_schema`), and `chisel` is the kernel.

## Status

**Phases 0, 1 and 2 are complete** (2026-10-11), and Phase 3 is under way. The latest tagged release
is [`v0.1.1`](https://github.com/garrickdabbs/carv-os/releases/tag/v0.1.1), signed, attested and
byte-for-byte reproducible on any machine; the completed Phase 2 and P3.1 work is currently unreleased
on `main`.

Today CarvOS boots under Limine on UEFI and BIOS, initializes the x86_64 platform (serial,
GDT/TSS/IDT, frame allocator, paging, heap, LAPIC, ACPI and PCIe), and brings up a
capability-protected kernel object registry. Kernel allocations are charged to budgets; a
preemptive scheduler enforces CPU budgets; blocking IPC transfers badges and revocable
capabilities; and I/O APIC interrupts can signal user-space Notifications. The kernel then loads
`userland/init` from a Limine module into a fresh address space and runs it in ring 3 with its root
CSpace. Forty-five in-kernel tests and ten boot scenarios (UEFI, BIOS, `hello`, `restart`, `console`, panic, double fault, page
fault, stack overflow, heap exhaustion) run on every PR.

User space is built on `carv-rt` (P3.1): `_start`, one wrapper per syscall, a heap that grows by mapping
frames charged to the program's budget, panic → exit, and `println!` (to `debug_putc` until a console
capability is installed), plus typed IPC helpers (P3.2) and `spawn` (P3.3). `init` creates an
endpoint via `invoke`, then starts the service manager `svcmgr` from the initrd; `svcmgr` checks the
BLAKE3 hash of each service binary, starts the services `svcmgr.conf` lists, each on its own budget with its own CSpace,
and restarts a service whose thread ends. The console service `cons` (P3.4) owns COM1 through an
I/O port capability: each client gets its own badged console capability, `cons` writes each
client's output a whole line at a time, and serial input goes through a line discipline (echo,
backspace, ^U). `userland/hello`
is a hello-world built separately from the kernel, which the `hello` boot scenario runs as the root
task. There is no filesystem, shell or device driver yet. Phase 3 is under way (epic
[#66](https://github.com/garrickdabbs/carv-os/issues/66), 2/4 tasks complete, P3.3 and P3.4 in review; scheduled for the
project board's Iteration 3 beginning 2026-10-24). Progress is tracked in
[`docs/PLAN.md` §11](docs/PLAN.md#11-status-tracker),
[`CHANGELOG.md`](CHANGELOG.md), and the
[CarvOS Prototype project board](https://github.com/users/garrickdabbs/projects/3) (one issue per
plan task, grouped by phase epic).

## Quick start

CarvOS runs in a virtual machine. You need Rust, QEMU, UEFI firmware, and `xorriso`.

**Fedora / RHEL**
```bash
sudo dnf install -y qemu-system-x86 edk2-ovmf xorriso gcc git
```

**Debian / Ubuntu**
```bash
sudo apt-get install -y qemu-system-x86 ovmf xorriso build-essential git
```

**Rust** (any platform) — `rust-toolchain.toml` pins the exact nightly and installs the components
and `x86_64-unknown-none` target automatically the first time you run `cargo`:
```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

**Build and boot**
```bash
git clone https://github.com/garrickdabbs/carv-os.git
cd carv-os
cargo xtask run
```
You should see the Limine menu, then (abridged):
```
CarvOS chisel v0.1.1 booting
  gdt/tss/idt: loaded (cs=0x8 ss=0x10 tss=0x18; double-fault IST top 0xffffffff800463f0)
  bootloader: Limine 11.4.1 (base revision 6)
  hhdm offset: 0xffff800000000000
  memory map: 33 entries, 463 MiB usable
  paging: adopted CR3 tables; kernel dynamic region at 0xffff900000000000
  heap: 1024 KiB at 0xffff900010000000 (0 bytes used by the allocator itself)
  apic: xAPIC id 0 at 0xfee00000 (mapped at 0xffff900020000000); timer 62640 ticks/ms (÷16, HPET; PIT reference 62640 ticks/ms), periodic at 1000 Hz on vector 32; PICs masked
  acpi: RSDP at 0x1fec9014 (revision 2), 6 tables: FACP APIC HPET MCFG WAET BGRT
  acpi: MADT: local APIC at 0xfee00000, 1 CPU(s) with APIC id(s) [0] (this CPU: 0), 1 I/O APIC(s) (id 0 at 0xfec00000, GSI base 0)
  acpi: HPET at 0xfed00000
  acpi: MCFG: PCIe segment 0 buses 0-255 ECAM at 0xe0000000
  pci: 7 function(s) found via ECAM
  pci: 0000:00:02.0 1af4:1001 class 01.00.00 virtio-blk
  pci: 0000:00:03.0 1af4:1000 class 02.00.00 virtio-net
  frames: 118529 free of 123842 (463 MiB); bitmap 30 KiB at 0x0; self-check ok (0x8000)
  ioapic: 24 inputs masked; GSI n arrives on vector 48 + n
  objects: root budget owns 459 MiB and the whole CPU; scheduler up (boot + idle threads)
  timer: LAPIC timer ticking at 1 kHz (98 ticks in 100 ms)
chisel: starting init (28096 bytes, entry 0x400000) as thread 3
init: hello from ring 3
init: created an endpoint via invoke
init: idle
```
Quit QEMU with `Ctrl-A` then `X`.

## Building

Everything goes through `cargo xtask` (a small Rust program in [`xtask/`](xtask/); no Makefiles).

| Command | What it does |
|---|---|
| `cargo xtask build [--release]` | Build the `chisel` kernel for `x86_64-unknown-none` and verify it is linked in the higher half, then build the ring-3 programs `userland/init`, `userland/hello`, `userland/chatter`, `userland/blkcheck`, `userland/randcheck`, `userland/date`, `userland/vstorecheck`, `userland/sh` and `userland/echo` and the services `services/svcmgr`, `services/cons`, `services/blkd`, `services/netd`, `services/randd`, `services/timed`, `services/vstore` and `services/authd` into `target/userland/` (every ISO ships `init` as the Limine module `boot():/boot/init`, and the services plus `svcmgr.conf` packed into `boot():/boot/initrd`). |
| `cargo xtask image [--release]` | Build a bootable ISO (`target/carv-os.iso`, UEFI + BIOS) and, if it is missing, a 64 MiB virtio disk (`target/data.img`) formatted as a vstore volume with `/system` and `/home` (an existing one keeps its data). `--release` strips debuginfo from the kernel and init copies inside the ISO; the unstripped ELFs stay in `target/`. |
| `cargo xtask mkfs [--out PATH] [--size MIB] [--force]` | Format a vstore volume (format v1, with `/system` and `/home`) in a host file, by default a 64 MiB `target/data.img`, using `carv-vstore-core` on the host. Refuses to replace an existing file unless `--force` is given. |
| `cargo xtask describe PROGRAM [--json] [--release]` | Build a ring-3 program (`date`, `vstore`, …) and print the command schema it embeds in its `.carv_schema` ELF section (P6.2): help text, or JSON with `--json`. `build` refuses a program whose schema is missing, does not decode or is not named after it. |
| `cargo xtask limine` | Fetch and verify the pinned Limine bootloader files (done automatically by `image`). |
| `cargo xtask run [flags]` | Build the image and boot it in QEMU with the serial console on your terminal. `--iso PATH` boots an existing image (e.g. a release) instead. `--shell` boots the console, `blkd`, `randd`, `timed`, `vstore` and `authd` instead of the usual services: choose a password for `admin` on the first boot, log in, and in the typed shell `sh` type `whoami` (P7.2), `useradd alice`, `passwd`, `logout` (P7.3), `grant /system/policy write` and `cd` there to add a rule for `alice` (P7.4), `echo 1 2 3 \| count`, `help`, `describe echo --json` (P6.3), `mkdir x`, `ls \| where kind == dir` (P6.5), or `log x`, `undo x --before 10m`, `diff x` (P6.6), or `caps`, `ps`, `kill timed`, `date`, `uptime` (P6.7). |
| `cargo xtask test [--host] [--kernel] [--integration] [--release] [--timeout SECS]` | **The one command every PR must pass**: host unit tests, the in-kernel test binary booted in QEMU, and the boot smoke scenarios. No selector runs all three. |
| `cargo xtask smoke [--release] [--timeout SECS] [--iso PATH] [--only NAME[,NAME…]]` | (`--only` runs just the named scenarios, to repeat one that failed.) Boot the image under UEFI and BIOS (checking that `init` starts `svcmgr`, `svcmgr` starts `cons`, the UEFI boot's `netd` hears QEMU's gateway answer ARP and its `vstore` mounts the volume `mkfs` made, with `/home` and `/system`), with `hello` as the root task, with a `svcmgr.conf` that kills `cons` once to check it is restarted (`restart`), with two `chatter` clients writing through `cons` at once while a line is typed on the serial port (`console`; every line must arrive whole), with `blkcheck` writing a pattern through `blkd`, then rebooting on the same fresh data disk and reading it back (`blk`), with `randcheck` reading 1 KiB through `randd` on two boots (`rand`; both samples must look random and differ), with `date` asking `timed` for the time (`date`; within a minute of the host), with lines typed into `sh` (`shell`: pipelines, history, `describe`, `help`, operators; `files`: build a tree under `/home` with `mkdir`, `write` and `touch`, list it with `ls \| where …`, `cp -r`, `cd`/`pwd`, `mv`, `rm -r`, and a path leading upwards refused; `history`: write, overwrite 12 s later, `undo --before 6s`, the first version back, `log` showing 3 commits, `diff`, a snapshot and an undo of the undo; `process`: the `caps` table, `ps`, `date` within two minutes of the host, `uptime`, and `kill timed` bringing back run 2), with `authd` creating the admin account from a password in the image and finding it again, hash verified, after a reboot (`users`), with `authd` asking for the admin password on the console (`setup`: too short, two that differ, then accepted, never shown), logging in (`login`: wrong passwords are refused and the fifth locks the name, the right one gives a shell in which `whoami` names uid 1 and `log` the same principal, P7.2), user commands (`accounts`: the admin adds `alice`, who cannot reach the admin's home or run the admin's commands, whose writes `log` shows under her name, and who changes her password, P7.3; `grant`: she is refused `/system/policy` until the admin adds a rule on a second boot, and refused again once the 20 s she got are over, P7.4), with `vstorecheck` acting for user 1000 through `vstore` on two boots of one fresh disk (`vstore`; `log` must name its principal and the program hash `svcmgr` recorded, a read-only capability must refuse a write and its storage limit a change too large), then with a deliberate panic, double fault, page fault, stack overflow and heap exhaustion, and check the serial output (also part of `test`). With `--iso`, boots that image and skips the scenarios that need their own command line, root task or services. Each scenario boots on its own disk in `target/smoke/` (a fresh volume, or blank for the rebooting ones), never `target/data.img`. |
| `cargo xtask release-check [--tag vX.Y.Z]` | Gate used by the release workflow: tag ↔ `[workspace.package] version` ↔ `CHANGELOG.md` section. |
| `cargo xtask docs-gate [--base REF]` | Fail if code changed without matching documentation changes (see [Contributing](#contributing)). |
| `cargo xtask perf [--runs N]` | Measure release-kernel and ISO size and boot timings (median of N boots) against budgets; report in `target/perf/report.md`. |
| `cargo xtask help` | List commands. |

`run` flags:

| Flag | Effect |
|---|---|
| `--release` | Optimised kernel. |
| `--bios` | Boot with SeaBIOS instead of OVMF/UEFI. |
| `--debug` | Log interrupts, CPU resets and guest errors to `target/qemu.log`. |
| `--timeout SECS` | Kill QEMU after `SECS` seconds and exit with status 124. Use this in scripts. |
| `--cmdline STR` | Kernel command line, passed through Limine. `panic-test` triggers a test panic. |

Notes:
- **KVM** is used when `/dev/kvm` is readable and writable; otherwise `xtask` falls back to TCG
  emulation (slow) and says so. On Fedora, add yourself to the `kvm` group if needed.
- **UEFI firmware** is probed at the usual Fedora, Debian and Arch paths. Override with
  `CARV_OVMF_CODE` and `CARV_OVMF_VARS`, or use `--bios`.
- **Limine** (v11.4.1) is downloaded once from a pinned commit; every file's SHA-256 is checked
  against the values in `xtask/src/main.rs` before it is used. A mismatch fails the build.
- `xtask` keeps external tools (xorriso, `limine bios-install`) quiet on success and prints their
  output on failure; set `CARV_XTASK_VERBOSE=1` to always see it.
- Plain `cargo build` / `cargo test` at the workspace root build only host code (`xtask`, and later
  the `crates/*` libraries); the kernel is built only through `xtask`.

## Testing

```bash
cargo xtask test            # everything a PR must pass: host tests, in-kernel tests in QEMU, boot smoke
cargo xtask test --kernel   # just the in-kernel tests (kernel/src/test.rs, `#[test_case]` functions)
```
In-kernel tests are ordinary functions marked `#[test_case]` in the kernel crate. `cargo xtask test`
builds them into a bootable test kernel, boots it under Limine in QEMU, and reads the result from the
`isa-debug-exit` exit code, so a hang, a triple fault or a panic all count as failures.

Before opening a PR, run all of these; each maps to a required CI check:

```bash
cargo xtask test                                                        # host + in-kernel + boot smoke
cargo xtask perf                                                        # size and boot-time budgets
cargo fmt --all --check
cargo clippy --workspace --exclude chisel --all-targets -- -D warnings  # host crates
cargo clippy -p chisel --target x86_64-unknown-none -- -D warnings      # kernel
cargo clippy -p carv-rt -p carv-virtio -p init -p hello -p svcmgr -p cons -p blkd -p netd -p randd -p timed -p chatter -p blkcheck -p randcheck -p date -p vstore -p vstorecheck -p authd -p sh -p echo --target x86_64-unknown-none -- -D warnings  # user space
cargo deny check                                                        # advisories, licenses, sources
cargo audit --deny warnings                                             # fresh RustSec database (cargo install cargo-audit)
```
CI runs these plus CodeQL and Scorecard; the workflows in [`.github/workflows/`](.github/workflows/) are
the definition of every check.

## Installing

CarvOS is a VM operating system. "Installing" means booting the ISO somewhere.

**QEMU (recommended)** — `cargo xtask run`, or by hand:
```bash
cargo xtask image
qemu-system-x86_64 -machine q35 -cpu max -m 512M -accel kvm \
  -drive if=pflash,unit=0,format=raw,readonly=on,file=/usr/share/edk2/ovmf/OVMF_CODE.fd \
  -cdrom target/carv-os.iso -boot d -serial stdio -display none
```

**libvirt / virt-manager, VirtualBox, VMware** — create an x86_64 VM (UEFI or BIOS firmware, 512 MiB
RAM is plenty), attach `target/carv-os.iso` as a CD-ROM, and add a serial console; all output goes
to the serial port. Only virtio block and network devices will be supported when drivers arrive.

**Real hardware** — not supported. The ISO is a hybrid image so `dd if=target/carv-os.iso of=/dev/sdX`
will boot Limine on a real machine, but nothing beyond the serial banner is exercised there.

**Releases** — [github.com/garrickdabbs/carv-os/releases](https://github.com/garrickdabbs/carv-os/releases).
Each tagged release ships `carv-os-vX.Y.Z-x86_64.iso`, a compressed blank data disk, the unstripped
`chisel-vX.Y.Z.elf` (for symbolising crash reports), `SHA256SUMS`, CycloneDX SBOMs, a Sigstore keyless
signature of the checksums, and the SLSA build provenance both in GitHub's attestation store and as assets
(`carv-os-vX.Y.Z.intoto.jsonl`, `carv-os-vX.Y.Z.provenance.sigstore.json`). Verify before booting:
```bash
sha256sum -c SHA256SUMS --ignore-missing
cosign verify-blob --bundle SHA256SUMS.sigstore.json \
  --certificate-identity-regexp '^https://github.com/garrickdabbs/carv-os/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com SHA256SUMS
gh attestation verify carv-os-vX.Y.Z-x86_64.iso -R garrickdabbs/carv-os
```
The ISO is reproducible on any machine: building the tagged commit yourself (`SOURCE_DATE_EPOCH=$(git log -1
--format=%ct) cargo xtask image --release`) yields the same bytes the release workflow verified by building
twice from different directories (the release profile uses cargo's `trim-paths`, and the ISO's kernel is
debuginfo-stripped).
A rolling, unsigned `nightly` pre-release tracks `main`. All `0.y.z` releases are marked pre-release.

## Repository layout

```
kernel/          chisel, the microkernel (no_std, x86_64-unknown-none):
                   arch/x86_64 (GDT, IDT, ports, PIC, PIT, APIC, syscalls), mm (frames, address
                   spaces, paging, heap, kernel stacks), platform (ACPI, PCI), capability-backed
                   objects, budgeted scheduler, blocking IPC, ELF loader, serial, kernel/ring-3 tests
crates/          pure, host-testable libraries: carv-frames (bitmap frame allocator), carv-abi
                   (syscall/IPC ABI types), carv-caps (CSpace + derivation tree), carv-budget
                   (CPU/memory/token-bucket accounting), carv-elf (ELF validation shared by the
                   kernel and carv-rt), carv-initrd (initrd archive with BLAKE3 hashes), carv-rt
                   (user-space runtime: `_start`, syscalls, heap, `println!`, IPC helpers, `spawn`;
                   hardware parts target-gated, P3.1–P3.3), carv-pci (BAR decoding and emulation,
                   shared by the kernel and drivers, P4.1), carv-virtio (virtio-drivers HAL for
                   user-space drivers, P4.1), carv-rtc (CMOS clock decoding and calendar
                   arithmetic, P4.4), carv-vstore-core (versioned object store format v1:
                   copy-on-write commits, dedup, mkfs/open, path operations, P5.2; history:
                   log, read at a commit, undo/restore, snapshots, retention GC, P5.4),
                   carv-value (shell values, strict CBOR codec, command schemas, table
                   renderer, P6.1), carv-fs (the file coreutils' paths, flags, entry records and
                   vstore directory-capability client, P6.5; history selectors, log records and
                   diffs, P6.6)
services/svcmgr/ service manager: starts services from the initrd, records hashes, restarts (P3.3);
                   serves `svc` itself for listing and stopping services (P6.7)
services/cons/   console service: COM1 output per client, serial input line discipline (P3.4)
services/blkd/   block device service: virtio-blk, sector read/write over shared frames (P4.1)
services/netd/   network service, driver half: virtio-net RX/TX, ARP (P4.2)
services/randd/  random number service: virtio-rng, random bytes over IPC (P4.3)
services/timed/  wall-clock time service: CMOS RTC over ports 0x70-0x71 (P4.4); uptime (P6.7)
services/vstore/ versioned object store service: directory capabilities, attenuation, transactions,
                   provenance from svcmgr's identity table, storage limits (P5.5, ADR-0009)
services/authd/  user accounts: records in /system/users, Argon2id hashes, first-boot admin setup
                   (P7.1, ADR-0010); login, lockout and user sessions (P7.2, ADR-0011);
                   account commands (P7.3, ADR-0012); time-limited grants under the rules in
                   /system/policy (P7.4, ADR-0013)
userland/init/   minimal ring-3 root task loaded as boot():/boot/init (P2.9), built on carv-rt
userland/hello/  hello-world ring-3 program on carv-rt (P3.1); the `hello` smoke scenario boots it as the root task
userland/chatter/ console test client (P3.4), run twice by the `console` smoke scenario
userland/blkcheck/ block device test client (P4.1), run on two boots by the `blk` smoke scenario
userland/randcheck/ random number test client (P4.3), run on two boots by the `rand` smoke scenario
userland/date/   prints the wall-clock time from timed (P4.4); the `date` smoke scenario compares it with the host
userland/vstorecheck/ vstore test client (P5.5), run on two boots by the `vstore` smoke scenario
userland/sh/     typed shell (P6.3): line editing with history, pipelines of typed values, built-ins
                 (operators `where get select sort-by take first count each to-json from-json`, P6.4,
                 `describe help history`, `cd pwd`, P6.5, and `caps ps kill date uptime clear`,
                 P6.7, `whoami`, P7.2, `useradd userdel passwd groups logout`, P7.3, and `grant`,
                 P7.4), rendering or `--json`; the `shell`, `files`, `history`, `process`, `login`,
                 `accounts` and `grant` smoke scenarios type into it
userland/echo/   writes its arguments to the pipeline as values (P6.3)
userland/{ls,cat,mkdir,rm,cp,mv,stat,touch,write}/ file coreutils (P6.5): work below the shell's
                 working directory through the vstore capability it grants them
userland/{log,undo,snapshot,diff}/ history coreutils (P6.6): commits of a path, undo and restore
                 as forward commits, snapshots, line and listing diffs
xtask/           cargo xtask: build, limine, image, run, smoke, test, perf, docs-gate, release-check, help
docs/PLAN.md     design, roadmap with task IDs, GitHub infrastructure, status
docs/abi.md      syscall and IPC ABI (v1, ADR-0002 plus the accepted ADR-0003 and proposed ADR-0004 to ADR-0006 addenda)
docs/adr/        architecture decision records
docs/vstore-format.md  versioned object store on-disk format v1 (P5.1, ADR-0007)
.github/         CI workflows, Dependabot, CODEOWNERS, PR and issue templates
CLAUDE.md        rules for AI coding agents working in this repo
CHANGELOG.md     Keep-a-Changelog; every PR adds a line under Unreleased
SECURITY.md      how to report a vulnerability
deny.toml        cargo-deny policy
```
More services join `services/` through Phase 8; the shell and core commands join `userland/` in Phase 6.

## Contributing

This is a solo hobby project built largely by AI coding agents following [`docs/PLAN.md`](docs/PLAN.md),
but the workflow is the same for anyone:

1. One task ID per branch and PR (`p1.2-frame-allocator`), titled `P1.2: …`.
2. Open a PR against `main`. All required checks must pass. Merge with a merge commit.
3. **Documentation travels with code.** The docs gate (`cargo xtask docs-gate`) fails a PR that
   changes code under `kernel/`, `crates/`, `services/`, `userland/`, `xtask/` or `Cargo.toml`
   without a `CHANGELOG.md` entry; changes `xtask` without updating this README, `CLAUDE.md` or the
   plan; changes CI workflows without updating the plan or README; or changes `docs/abi.md` without
   a *new* ADR. The CHANGELOG check is content-based: something must be added under `## [Unreleased]`
   (a release PR, which moves those entries under a new `## [x.y.z]` heading, satisfies it that way).
   Dependabot PRs are exempt. If a change genuinely needs no docs, write
   `docs-gate: skip — <reason of at least 20 characters>` in the PR body; a bare marker fails the gate.
   In CI the gate runs from the base branch's copy of `xtask`, so a PR cannot change the rules it is
   judged by. Run `cargo xtask docs-gate` locally before opening a PR; Claude Code settings are
   deliberately not committed (`.claude/` is gitignored), so a local Stop hook that runs the gate is an
   optional personal setting in `.claude/settings.local.json`, not repository policy.
4. Every `unsafe` block carries a `// SAFETY:` comment. Kernel code never adds a way around
   capability checks.

## Security

CarvOS is a hobby OS with **no security guarantees**. See [`SECURITY.md`](SECURITY.md) for how to
report a problem anyway, and [`docs/PLAN.md` §7.3](docs/PLAN.md#73-security) for the supply-chain
controls on this repository.

## License

[MIT](LICENSE). Copyright (c) 2026 Garrick Dabbs.
