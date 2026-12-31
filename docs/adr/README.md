# Architecture Decision Records

One file per decision, numbered, never edited after acceptance except to change `Status`
(e.g. to *Superseded by ADR-000N*). A new ADR is required for any change to `docs/abi.md` after the
ABI freeze (P2.10), to a pillar design in `docs/PLAN.md` §3.3, or to a key technical decision in §2.
Propose one with the *Architecture decision proposal* issue template.

Format (Michael Nygard's): **Context** — what forces the decision; **Decision** — what we do;
**Alternatives considered**; **Consequences** — what gets easier, harder, or must change.

| ADR | Title | Status |
|---|---|---|
| [0001](0001-microkernel-rust-x86_64.md) | Capability microkernel in Rust for x86_64, booted by Limine, tested in QEMU | Accepted |
| [0002](0002-abi-v1-and-root-elf.md) | Version-1 syscall/IPC ABI and root-task ELF contract | Accepted |
| [0003](0003-abi-v1-addendum-invoke-and-root-cspace.md) | ABI v1 addendum: syscall results, `invoke` methods, IPC capability transfer, root CSpace | Accepted |
| [0004](0004-abi-v1-addendum-spawn-from-user-space.md) | ABI v1 addendum: spawning processes from user space (CSpace objects, invoke methods 9–14) and the initrd | Proposed |
| [0005](0005-abi-v1-addendum-io-ports-and-badged-copies.md) | ABI v1 addendum: I/O port capabilities (object type 11, invoke methods 15–17) and badged `CSPACE_COPY` | Proposed |
| [0006](0006-abi-v1-addendum-pci-devices-dma-and-shared-frames.md) | ABI v1 addendum: PCI device capabilities (object type 12), DMA memory, shared frames and unmapping (invoke methods 18–25) | Proposed |
| [0007](0007-vstore-on-disk-format-v1.md) | vstore on-disk format, version 1 (P5.1) | Accepted |
| [0008](0008-vstore-v1-gc-and-allocation-rules.md) | vstore v1 writer rules for GC, snapshots and space (P5.4) | Proposed |
| [0009](0009-vstore-service-capabilities-and-provenance.md) | vstore service: directory capabilities, provenance from `svcmgr`'s identity table, storage charges (P5.5) | Proposed |
| [0010](0010-user-accounts-and-authd.md) | User accounts in vstore, Argon2id hashes and first-boot setup (P7.1) | Proposed |
| [0011](0011-login-and-sessions.md) | Login, user sessions and acting for a user in vstore (P7.2) | Proposed |
| [0012](0012-account-commands.md) | Account commands, served by authd to running sessions (P7.3) | Proposed |
| [0013](0013-grants-and-policy.md) | Time-limited grants under a policy file (P7.4) | Proposed |
