# ADR-0005: ABI v1 addendum — I/O port capabilities and badged capability copies

- **Status:** Proposed (2026-12-16); accepted when the maintainer approves the P3.4 PR
- **Deciders:** maintainer
- **Related:** P3.4 (#70), ADR-0003, ADR-0004; `docs/abi.md`, `crates/carv-abi`

## Context

P3.4 asks for `cons`, a user-space console service that owns the serial port, multiplexes the
output of several clients without mixing their lines, and handles input with a line discipline.
ABI v1 plus ADR-0003 and ADR-0004 cannot express that:

1. **No way to reach a port-mapped device from ring 3.** COM1 is a 16550 UART at ports
   0x3f8–0x3ff; only the kernel can execute `in`/`out`. Handing a driver the I/O privilege level
   or the whole I/O permission bitmap would be ambient authority over every port in the machine.
2. **No way to tell clients apart.** Badges exist (IPC capability transfer, ADR-0003, and
   `recv` reports them), but nothing lets a parent *mint* a badged copy, so every client of a
   server holding a copy of one endpoint looks the same.

## Decision

Additive only — no existing number, code, layout or bit changes, so the ABI stays version 1:

1. **Object type 11, `IoPort`:** a range of at most 64 x86 I/O ports. `IO_PORT_GET` (method 15,
   on the IRQ-control capability, which already stands for "the right to hand out devices")
   creates one in an empty slot, charged to the caller's budget like an `Irq`. A port belongs to
   at most one IoPort object at a time, and ports the kernel drives itself are refused with
   `PermissionDenied`: the PICs (0x20, 0xa0), the PIT (0x40–0x43) and port 0x61, PCI
   configuration (0xcf8–0xcff) and QEMU's `isa-debug-exit` (0xf4–0xf7). `IO_PORT_IN` (16, `READ`) and
   `IO_PORT_OUT` (17, `WRITE`) access one port of the range with width 1, 2 or 4. The kernel
   performs the access; no I/O privilege is granted to ring 3.
2. **`CSPACE_COPY` `a3` is the copy's badge** (it had to be 0): 0 keeps the source's badge; a
   nonzero badge needs an unbadged source (`PermissionDenied` otherwise), so a holder of a badged
   capability cannot forge another client's badge. This is how `svcmgr` gives every console client
   its own badge and the server an unbadged copy.
3. **COM1 is shared on purpose.** The kernel still writes its own log and `debug_putc` to COM1
   (which is why COM1 is not in the refused list); `cons` takes over COM1 input and client output.
   Programs without a console capability keep using `debug_putc`, so early boot, panics and
   `svcmgr`'s own log stay visible even when `cons` is dead. Output from the two paths can
   interleave byte by byte; whole client lines from `cons` cannot.
4. **User-space conventions (not kernel ABI):** the console protocol (`carv_rt::console` labels
   WRITE, READ, LINE, LINE_PART, NOTHING, INPUT) and the slot layout `svcmgr` gives services
   (`services/svcmgr/src/lib.rs`).

## Alternatives considered

- **A per-thread I/O permission bitmap in the TSS:** real `in`/`out` from ring 3 is faster, but
  the bitmap must be swapped on every context switch and kept in step with capability revocation;
  a syscall per access is plenty for a 115 200 baud UART.
- **A dedicated `ENDPOINT_MINT` method:** the same as a badged `CSPACE_COPY`, but only between
  slots of the caller's own CSpace; `svcmgr` copies into the child's CSpace anyway.
- **Keeping the serial port in the kernel** and adding a console syscall: puts a line discipline
  and per-client buffering in ring 0, against the plan's thin-kernel rule.
- **Removing `debug_putc`:** would leave no output path while `cons` restarts or before it starts.

## Consequences

`carv-abi` gains `ObjectType::IoPort`, methods 15–17 and `io_port::MAX_PORTS`; `carv-caps` gains
`transfer_badged`. Device drivers in later phases get their ports the same way `cons` does, and a
driver holds only the ports it was given. Kernel diagnostics and `cons` share COM1, so a line
printed through `debug_putc` while `cons` is writing may split one of `cons`'s lines on screen;
the bytes `cons` sends for one client line are still contiguous.
