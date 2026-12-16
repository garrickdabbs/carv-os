# ADR-0004: ABI v1 addendum — spawning processes from user space, and the initrd

- **Status:** Proposed (2026-12-16); accepted when the maintainer approves the P3.3 PR
- **Deciders:** maintainer
- **Related:** P3.3 (#69), ADR-0002, ADR-0003; `docs/abi.md`, `crates/carv-abi`

## Context

P3.3 asks for `spawn(elf, caps, budget)` in `carv-rt` and a service manager (`svcmgr`) that loads
programs from a Limine-module initrd, records the BLAKE3 hash of each, and restarts services that
die. ABI v1 plus ADR-0003 cannot express that from ring 3:

1. **No way to fill another address space.** `ADDRESS_SPACE_MAP` maps zeroed frames; a parent has
   no way to put a program's bytes into its child's pages.
2. **No separate CSpace.** `THREAD_START` runs the new thread in the *caller's* CSpace, so every
   child would hold all of its parent's authority — the ambient authority CARV exists to remove.
3. **No way to notice a death.** A ring-3 fault kills the thread, but nobody is told.
4. **No way to clean up a dead process** whose objects (endpoints, frames, its heap pages) the
   parent holds no capabilities to.
5. **No way to read the initrd.** Only the kernel sees Limine modules.

## Decision

Additive only — no existing number, code, layout or bit changes, so the ABI stays version 1:

1. **Object type 10, `CSpace`**, created by `BUDGET_CREATE` with `a2` = slots (0 → 64, at most
   1024), charged 64 bytes plus 64 per slot. A CSpace object outlives the threads running in it;
   destroying it (refused while a started thread runs in it) destroys its table and every
   capability in it. CSpaces the kernel makes for `init` keep their old lifetime.
2. **New `invoke` methods 9–14:**
   - `ADDRESS_SPACE_WRITE` (9): copy up to 4096 bytes from the caller's memory into mapped pages
     of an address space, **refused while any started thread runs in it**, so a running program's
     executable pages stay unwritable (W^X holds for every address space in use).
   - `CSPACE_COPY` (10): copy a capability into a CSpace object, attenuated, as a *child* in the
     derivation tree (needs `GRANT` on the source, like IPC transfer in ADR-0003), so revoking the
     parent's capability removes the child's copy.
   - `THREAD_BIND_CSPACE` (11): an unstarted thread will run in that CSpace instead of the caller's.
   - `THREAD_BIND_EXIT` (12): signal a notification once when the thread ends (exit, destroy, fault).
   - `THREAD_READ` (13): the thread's state (inactive / alive / dead) and exit reason.
   - `BUDGET_RECLAIM` (14): stop every thread the budget's subtree pays for, then destroy everything the subtree pays for (deepest budgets first), then the budget.
     The root budget is refused before anything is touched.
3. **Root task:** if a `boot/initrd` module exists, the kernel maps a read-only copy (charged to the
   root budget) at `init::INITRD_BASE = 0x2000_0000` (at most 512 MiB) and passes its length in
   `rdi` (0 without one).
4. **User-space conventions (not kernel ABI):** a spawned process's CSpace mirrors the root task's
   layout (0 budget, 1 thread, 2 address space, 3 empty, granted caps from 4). The initrd format is
   defined by `crates/carv-initrd` (a flat table, a BLAKE3 hash per file).

## Alternatives considered

- **Kernel-side `spawn` syscall** taking an ELF: puts a parser and a policy in ring 0 and grows the
  kernel; the plan puts `spawn` in `carv-rt`.
- **Mapping one Frame into two address spaces** to copy through: needs shared-frame reference
  counting and unmap; `ADDRESS_SPACE_WRITE` is a bounded copy with no new sharing.
- **Extending `THREAD_START`** with a CSpace argument: all four argument registers are taken.
- **Polling threads** instead of exit notifications: burns CPU and still needs `THREAD_READ`.
- **Passing the initrd as a Frame capability list:** many capabilities for a read-only blob; a
  fixed read-only mapping is simpler and is charged like any other page.

## Consequences

`carv-abi` gains `ObjectType::CSpace`, methods 9–14, `WRITE_MAX_BYTES`, `cspace`, `thread_state`,
`thread_exit`, `init::INITRD_BASE` and `init::INITRD_MAX_BYTES`. Kernel thread objects now keep their
exit reason after the scheduler frees the control block. `carv-rt` gains `spawn` and a slot
allocator; ELF validation moves from the kernel into the shared pure crate `carv-elf`. A process
started by `svcmgr` holds exactly the capabilities it was granted, and its whole footprint is
reclaimed through its budget.
