# CarvOS ABI — version 1

**Status: frozen by ADR-0002 (2026-09-30).** This document is the source of truth for the shared
types in `carv-abi`. P2.1 provides the corresponding representation-stable Rust definitions;
future changes must update this document and the crate together.

## Syscalls

`syscall` receives its number in `rax` and arguments in `rdi, rsi, rdx, r10, r8, r9`.
The currently assigned numbers are:

| Number | Name | Purpose |
|---:|---|---|
| 0 | `debug_putc` | Write one debug byte to the kernel serial console (all builds until the console service, P3.4; see ADR-0003) |
| 1 | `send` | Send an IPC message |
| 2 | `recv` | Receive an IPC message |
| 3 | `call` | Send and wait for a reply |
| 4 | `reply_recv` | Reply and receive (server fast path) |
| 5 | `signal` | Signal a notification |
| 6 | `wait` | Wait for a notification |
| 7 | `yield` | Yield the current thread |
| 8 | `invoke` | Invoke a method on a kernel object |

## Errors

Errors are returned as nonzero `u64` values. Zero is reserved for success. `Error` currently
assigns codes 1–9 to invalid operation, invalid capability, permission denied, invalid argument,
would block, closed endpoint, budget exhausted, out of memory, and message too large, respectively.
Unknown values must be handled as an unassigned error.

## IPC message layout

`Message` is `#[repr(C)]` and 96 bytes, aligned to 8 bytes:

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | operation-specific `label` |
| 8 | 8 | `info`: word count in bits 0–7, capability count in bits 8–15 |
| 16 | 48 | six `u64` payload words |
| 64 | 32 | four `u64` capability handles |

Only the counts encoded in `info` are valid. Small messages use registers; larger protocol data
will use the per-thread IPC buffer in a later task.

## Capability rights

Rights are a six-bit `u8` mask:

| Bit | Name | Meaning |
|---:|---|---|
| 0 | `READ` | Read an object |
| 1 | `WRITE` | Modify an object |
| 2 | `GRANT` | Grant a capability |
| 3 | `EXEC` | Execute an object |
| 4 | `DERIVE` | Copy/derive a capability |
| 5 | `REVOKE` | Revoke descendants |

Undefined bits are rejected by `Rights::from_bits`; rights can only be attenuated by later
capability operations.

## Root task ELF contract

Limine supplies `init` as a module. The kernel accepts ELF64, little-endian, current-version,
x86-64 `ET_EXEC` or already-relocated `ET_DYN` images. Each `PT_LOAD` must fit in the module,
have `p_filesz <= p_memsz`, use page-compatible offset/address alignment, and not be both writable
and executable. `p_memsz - p_filesz` is zero-filled. The entry must lie in an executable segment.
The initial CSpace contains the system's untyped authority; subsequent authority is transferred
only through capabilities.

## Addendum: syscall results, `invoke` methods and the root CSpace (ADR-0003)

This addendum is additive: it assigns meaning to registers and values that v1 left unspecified
and changes none of the numbers, codes, layouts or bits above.

**Results.** Every syscall returns its status in `rax` (0 or an `Error` code) and up to two
results in `rdx` and `rsi`. `rcx` and `r11` are clobbered by `syscall`/`sysret`; every other
register is preserved. A thread that faults in ring 3 is killed; the kernel keeps running.

**IPC registers.** `send`/`call` take the endpoint slot in `rdi` and a pointer to a `Message` in
user memory in `rsi`; `recv` takes the endpoint slot and a pointer to a `Message` to fill;
`reply_recv` takes the endpoint slot, a pointer to the reply `Message` (the reply is sent to the
thread whose `call` was last received) and the same buffer receives the next message. `recv` and
`reply_recv` return the sender's badge in `rdx` and the label in `rsi`; `call` returns the reply
in its buffer and the reply's label in `rsi`. `signal` takes a notification slot and counts one
signal; `wait` blocks until the count is nonzero, returns it in `rdx` and resets it to zero.
Interrupts bound to a notification signal it the same way. Rights: `send`/`call`/`signal` need `WRITE`, `recv`/`wait` need `READ`, and
attaching capabilities to a message needs `GRANT` on each of them. Transferred capabilities land
in the receiver's first empty slots as *children* of the sender's capabilities (revoking the
sender's capability revokes them), and the received message's capability words name those slots.

**`invoke`.** `invoke(cap, method, a0, a1, a2, a3)` takes the slot in `rdi`, the method in `rsi`
and arguments in `rdx, r10, r8, r9`.

| Method | Name | Object | Effect |
|---:|---|---|---|
| 0 | `DESCRIBE` | any | `rdx` = object type, `rsi` = rights bits |
| 1 | `DESTROY` | any but the root budget | destroys the object and credits its budget (`WRITE`) |
| 2 | `BUDGET_READ` | Budget | `rdx` = memory used, `rsi` = memory limit (`READ`) |
| 3 | `BUDGET_CREATE` | Budget | creates object type `a0` in empty slot `a1`, charged to this budget; a child budget gets CPU `a2` ns per period and `a3` bytes, carved out of this one (`WRITE`) |
| 4 | `THREAD_START` | Thread | starts at `rip = a0`, `rsp = a1`, `rdi = a2` in the address space in slot `a3` (`u64::MAX` = the caller's), sharing the caller's CSpace (`WRITE`) |
| 5 | `ADDRESS_SPACE_MAP` | AddressSpace | maps a zeroed frame at page `a0` with flags `a1` (bit 0 write, bit 1 exec; both together rejected) (`WRITE`) |
| 6 | `IRQ_CONTROL_GET` | IrqControl | creates an `Irq` capability for GSI `a0` in empty slot `a1`, charged to the caller's budget (`WRITE`) |
| 7 | `IRQ_BIND` | Irq | delivers the line to the notification in slot `a0` and unmasks it (`WRITE`) |
| 8 | `IRQ_UNBIND` | Irq | masks the line and drops the binding (`WRITE`) |

Object types: 1 Thread, 2 AddressSpace, 3 Frame, 4 Endpoint, 5 Notification, 6 Budget, 7 Reply,
8 Irq, 9 IrqControl. The kernel refuses to destroy a budget that still pays for objects or an
address space a live thread uses.

**Root CSpace.** `init` starts with a 64-slot CSpace: slot 0 the root budget (all CPU and the
memory left after boot — the system's untyped authority), slot 1 its own thread, slot 2 its
address space, slot 3 the IRQ control capability; slots 4–63 are empty. Its stack is 4 pages
below `0x7fff_0000_0000`; user pages lie below `0x7fff_ffff_f000`.

## Addendum: spawning from user space and the initrd (ADR-0004)

Additive, like ADR-0003: nothing assigned above changes.

**Object type 10, `CSpace`:** a capability table a thread can run in. `BUDGET_CREATE` with type 10
takes the slot count in `a2` (0 = 64, at most 1024) and charges 64 bytes plus 64 per slot. It
outlives the threads that run in it; `DESTROY` (refused while a started thread runs in it) removes
the table and every capability in it.

| Method | Name | Object | Effect |
|---:|---|---|---|
| 9 | `ADDRESS_SPACE_WRITE` | AddressSpace | copies `a2` ≤ 4096 bytes from the caller's memory at `a1` to `a0`, whose pages must be mapped (any permissions); refused (`InvalidOperation`) while a started thread runs in the address space (`WRITE`) |
| 10 | `CSPACE_COPY` | CSpace | copies the caller's slot `a0` into this CSpace's empty slot `a1` with rights `a2` ⊆ the source's, as a child of the source; the source needs `GRANT`; `a3` must be 0 (ADR-0005: `a3` is the badge) (`WRITE`) |
| 11 | `THREAD_BIND_CSPACE` | Thread | the unstarted thread runs in the CSpace in slot `a0` once `THREAD_START`ed (`WRITE` on both) |
| 12 | `THREAD_BIND_EXIT` | Thread | signals the notification in slot `a0` once when the thread ends, for any reason; at once if it already has (`WRITE` on both) |
| 13 | `THREAD_READ` | Thread | `rdx` = state (0 inactive, 1 alive, 2 dead), `rsi` = exit (0 none, 1 destroyed, 2 faulted) (`READ`) |
| 14 | `BUDGET_RECLAIM` | Budget | stops every thread the budget or any budget under it pays for, then destroys everything they pay for (deepest budgets first) and the budget; refuses the root budget (`WRITE`). If the caller's own thread was among them, the call does not return |

**Initrd.** If Limine supplies a module whose path ends in `/initrd`, the kernel maps a read-only,
non-executable copy into `init` at `0x2000_0000` (at most 512 MiB; charged to the root budget) and
starts `init` with its length in `rdi` (0 when there is none). Its format is user-space convention
(`crates/carv-initrd`), not kernel ABI.

## Addendum: I/O port capabilities and badged copies (ADR-0005)

Additive, like ADR-0003 and ADR-0004.

**Object type 11, `IoPort`:** a range of at most 64 I/O ports, charged like an `Irq`. A port
belongs to one IoPort object at a time (`InvalidOperation` if claimed). Ports the kernel drives are refused (`PermissionDenied`):
0x20–0x21, 0x40–0x43, 0x61, 0xa0–0xa1, 0xcf8–0xcff and 0xf4–0xf7. COM1 (0x3f8) is not: the kernel's
own log and `debug_putc` keep writing to it while a user-space console drives it too.

| Method | Name | Object | Effect |
|---:|---|---|---|
| 15 | `IO_PORT_GET` | IrqControl | creates an IoPort capability for the `a1` ports from port `a0` in the caller's empty slot `a2`; `rdx` = the slot (`WRITE`) |
| 16 | `IO_PORT_IN` | IoPort | `rdx` = the value read from the port at offset `a0` of the range, width `a1` ∈ {1, 2, 4} (`READ`) |
| 17 | `IO_PORT_OUT` | IoPort | writes `a2` to the port at offset `a0` of the range, width `a1` ∈ {1, 2, 4} (`WRITE`) |

**`CSPACE_COPY` badge:** `a3` is the copy's badge. 0 keeps the source's badge; a nonzero badge
needs an unbadged source (`PermissionDenied` otherwise).

## Addendum: PCI devices, DMA memory and shared frames (ADR-0006)

Additive, like ADR-0003 to ADR-0005.

**Object type 12, `PciDevice`:** one PCI function (not a bridge), charged like an `Irq`; a
function belongs to one PciDevice object at a time. Its BARs are sized when it is created.
Destroying it turns the device's bus mastering off and unmaps its BARs everywhere.

| Method | Name | Object | Effect |
|---:|---|---|---|
| 18 | `PCI_DEVICE_GET` | IrqControl | creates a PciDevice capability for the `a1`-th function (from 0) with id `a0 = vendor << 16 \| device` in the caller's empty slot `a2`; `rdx` = the slot, `rsi` = the location (segment ≪ 16 \| bus ≪ 8 \| device ≪ 3 \| function) (`WRITE`) |
| 19 | `PCI_CONFIG_READ` | PciDevice | `rdx` = the 32-bit configuration register at offset `a0` (4-aligned, < 4096) (`READ`) |
| 20 | `PCI_CONFIG_WRITE` | PciDevice | writes `a1` to the register at `a0`; only offset 0x04 (command/status) and offsets ≥ 0x40 are writable (`PermissionDenied` otherwise) (`WRITE`) |
| 21 | `PCI_BAR_INFO` | PciDevice | BAR `a0` (0–5): `rdx` = address \| flags (bit 0 I/O; for memory BARs bit 2 64-bit and bit 3 prefetchable; for I/O BARs bits 2–3 are part of the port), `rsi` = size (0: none, or the upper half of a 64-bit BAR) (`READ`) |
| 22 | `PCI_BAR_MAP` | PciDevice | maps memory BAR `a0` (page aligned, ≥ 4096 bytes) at page `a1` of the address space in slot `a2` (`u64::MAX` = the caller's), uncached, writable, not executable; page tables charged to that address space (`WRITE` on both) |
| 23 | `PCI_DMA_MAP` | PciDevice | maps `a1` (1–64) physically contiguous zeroed frames at page `a0` of the address space in slot `a2` (`u64::MAX` = the caller's), writable, not executable, charged to it; `rdx` = the first frame's physical address. They cannot be unmapped; when that address space is destroyed the device's bus mastering is turned off first (`WRITE` on both) |
| 24 | `FRAME_MAP` | Frame | maps the frame at page `a0` of the address space in slot `a2` (`u64::MAX` = the caller's) with `map` flags `a1` (`WRITE` only, which needs `WRITE` on the frame); the frame lives while any address space maps it (`READ` on the frame, `WRITE` on the address space) |
| 25 | `ADDRESS_SPACE_UNMAP` | AddressSpace | unmaps the page at `a0` and credits its charge; DMA pages are refused (`InvalidOperation`), an unmapped address is `InvalidArgument` (`WRITE`) |

Mapping methods fail with `InvalidArgument` for an unaligned or out-of-range address and
`InvalidOperation` if a page is already mapped. The kernel never copies IPC data through a BAR
mapping.

## Compatibility

This is v1. Any change to syscall numbers, error values, message layout, rights bits, or the root
task contract requires a new ADR and a version bump.
