# ADR-0006: ABI v1 addendum — PCI device capabilities, DMA memory and shared frames

- **Status:** Proposed (2026-12-16); accepted when the maintainer approves the P4.1 PR
- **Deciders:** maintainer
- **Related:** P4.1 (#79), P4.2–P4.3 (#80, #81), ADR-0003, ADR-0004, ADR-0005; `docs/abi.md`,
  `crates/carv-abi`

## Context

Phase 4 moves the virtio drivers into user space (PLAN §2: `virtio-drivers` over the PCI
transport, one service per device). P4.1 asks for `blkd`, which drives virtio-blk "with DMA
frames from its budget" and offers a block read/write IPC API. ABI v1 plus ADR-0003 to ADR-0005
cannot express that:

1. **No way to reach a PCI function.** The kernel enumerates PCI over ECAM (P1.7), but a driver
   can neither read its device's configuration space nor reach the registers behind its BARs.
   Port I/O (ADR-0005) does not help: modern virtio devices put their registers in memory BARs.
2. **No DMA memory.** A device reads and writes memory by *physical* address. `ADDRESS_SPACE_MAP`
   hands out single zeroed pages whose physical addresses user space never learns, and virtqueues
   need several physically contiguous pages.
3. **No way to move bulk data between processes.** A message carries six words. A block API that
   copied a 512-byte sector 40 bytes at a time would need 13 round trips per sector, and the
   versioned store (P5.5) will move 64 KiB blobs. Frame objects exist (ADR-0003) but cannot be
   mapped, and nothing can be unmapped.

## Decision

Additive only — no existing number, code, layout or bit changes, so the ABI stays version 1:

1. **Object type 12, `PciDevice`:** one PCI function. `PCI_DEVICE_GET` (method 18, on the
   IRQ-control capability, which already stands for "the right to hand out devices") creates one
   for the `n`-th function with a given `vendor << 16 | device` id, charged to the caller's budget
   like an `Irq`, and reports the function's location. Bridges (header type 1, or class 0x06:
   host, ISA/LPC and PCI-to-PCI bridges) are refused; a function belongs to one PciDevice object
   at a time. The kernel sizes the function's BARs once, when the object is created.
2. **Configuration space** (methods 19, 20): 32-bit reads anywhere in the 4 KiB space; writes
   only to the command/status register and from offset 0x40 on (capabilities such as virtio's and
   MSI-X, device-specific space). Identity registers, BARs, the expansion ROM and the interrupt
   line are the firmware's, so **a driver can never move a BAR over RAM** and then map it. Drivers
   that size BARs themselves (the `virtio-drivers` crate does) get the kernel's sizes back from
   `PCI_BAR_INFO` (method 21) and answer their own sizing writes from that description
   (`carv_pci::BarShadow`, a user-space convention). `PCI_BAR_INFO`'s address word carries the
   flags in its low bits as the BAR register does: bits 0–3 for a memory BAR (I/O, 64-bit,
   prefetchable), but only bits 0–1 for an I/O BAR, whose bits 2–3 are port bits.
3. **`PCI_BAR_MAP`** (method 22) maps a whole memory BAR (page aligned, at least a page) into an
   address space, uncached and never executable. The page-table entry is tagged as device memory,
   so the address space never frees it and the kernel never copies through it (an IPC buffer
   pointed at a BAR is refused). Destroying the PciDevice unmaps its BARs from every address space
   that still maps them.
4. **`PCI_DMA_MAP`** (method 23) maps up to 64 physically contiguous zeroed frames (the frame
   allocator gains `allocate_contiguous`), charged to the address space's budget like any page,
   and returns the first one's physical address. DMA pages cannot be unmapped, and **when the
   address space is destroyed the kernel turns the device's bus mastering off before the frames
   are freed**, so a driver that dies mid-request cannot make its device write into memory that
   has been reused.
5. **Shared frames** (method 24, `FRAME_MAP`): a Frame object's frame can be mapped into any
   address space (read-only, or writable with `WRITE` on the frame). The frame is reference
   counted: the Frame object holds one reference until it is destroyed and each mapping holds one,
   so destroying the object never leaves another address space mapping freed memory — a client
   cannot crash a server that mapped its buffer by destroying it.
6. **`ADDRESS_SPACE_UNMAP`** (method 25) unmaps one page and credits its charge: an owned page is
   freed, a shared frame loses a reference, a BAR page simply goes; DMA pages are refused.
7. **Software bits in the page-table entry** (bits 9–11) record which of these a user page is, so
   teardown frees exactly what the address space owns. This is kernel-internal, not ABI.
8. **User-space conventions (not kernel ABI):** the block protocol (`services/blkd`), the
   `svcmgr.conf` settings `pci=`, `serves=` and `uses=` with their slots
   (`services/svcmgr/src/lib.rs`), the virtual-address layout of `carv-virtio`, and its
   bounce-buffer `Hal::share` (a driver does not know its heap's physical addresses, so every
   buffer handed to a device is copied through a DMA pool).

## Alternatives considered

- **Giving drivers raw physical memory or I/O privilege:** ambient authority over every device
  and all of RAM.
- **A kernel-side ECAM window per driver** (map the function's 4 KiB configuration page into the
  driver): faster, but the driver could then rewrite its BARs and point them at RAM.
- **Keeping the drivers in the kernel:** contradicts the plan's thin-kernel rule, and every driver
  bug would be a kernel bug.
- **Translating arbitrary user buffers to physical addresses for DMA (`share` without a bounce):**
  zero-copy, but the kernel would have to pin pages and expose physical addresses of ordinary
  memory; the bounce pool costs one copy per request, which is negligible for a hobby disk.
- **Data in IPC messages** for `blkd`: no ABI change, but 13 round trips per sector and no path
  to P5.5's blob sizes.
- **IOMMU confinement of DMA:** the honest fix for "a bus-mastering device can write anywhere",
  but QEMU's q35 has no IOMMU by default and the plan targets virtio only (PLAN §1, *Non-goals*).

## Consequences

`carv-abi` gains `ObjectType::PciDevice`, methods 18–25 and the `pci` module; a new pure crate
`carv-pci` (BAR decoding, BAR-register emulation, the writable-register rule) is shared by the
kernel and drivers; `carv-frames` gains contiguous allocation; `carv-rt` gains wrappers;
`carv-virtio` is the `virtio-drivers` HAL every virtio service uses. `xtask` attaches the virtio
devices as modern-only (`disable-legacy=on`), so their device ids are the virtio 1.0 ones
(0x1041 net, 0x1042 blk, 0x1044 rng).

Still missing, deliberately:

- **Interrupts for PCI devices.** `IRQ_CONTROL_GET` refuses level-triggered lines and MSI-X needs
  vector allocation in the kernel, so the drivers poll their used rings and yield while they wait.
  MSI-X delivery to a Notification is a later addendum.
- **DMA is not confined.** Without an IOMMU, holding a bus-mastering device's capability is
  holding the right to write any physical memory through it. Only `svcmgr` (through IRQ control)
  decides which service gets which device.
- **No capability-slot delete.** A capability someone sends a server lands in its CSpace and
  stays; servers such as `blkd` ignore them. A slot-delete method belongs with the next ABI
  addendum that needs it.
- **BAR mappings live as long as the PciDevice object or the address space**, not as long as the
  capability used to make them: revoking a copied capability does not unmap.
